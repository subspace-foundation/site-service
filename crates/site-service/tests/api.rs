//! The HTTP API end to end: real routes, an in-memory database, a manual clock and a mailer that
//! keeps what it sends.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use site_accounts::{Accounts, ManualClock, MemoryMailer, mail};
use site_service::ratelimit::{Limit, RateLimiter, Scope};
use site_service::{AppState, router};
use tower::ServiceExt;

const ORIGIN: &str = "https://example.org";
const PW: &str = "correct horse";
const COOKIE: &str = "__Host-fsid";

struct Site {
    app: Router,
    clock: Arc<ManualClock>,
    mail: Arc<MemoryMailer>,
}

fn site() -> Site {
    site_with(|rl| rl)
}

fn site_with(limits: impl FnOnce(RateLimiter) -> RateLimiter) -> Site {
    let clock = Arc::new(ManualClock::at(1_800_000_000));
    let mail = Arc::new(MemoryMailer::new());
    let accounts = Accounts::in_memory(ORIGIN, clock.clone(), mail.clone()).expect("accounts");
    let state = AppState::new(
        accounts,
        limits(RateLimiter::new(clock.clone())),
        clock.clone(),
        ORIGIN,
        true,
        true,
    );
    Site {
        app: router(state),
        clock,
        mail,
    }
}

struct Answer {
    status: StatusCode,
    body: Value,
    set_cookie: Option<String>,
    headers: axum::http::HeaderMap,
}

impl Answer {
    fn code(&self) -> &str {
        self.body["error"]["code"].as_str().unwrap_or("")
    }
    /// The session token from Set-Cookie.
    fn session(&self) -> String {
        let c = self.set_cookie.as_deref().expect("a cookie was set");
        c.strip_prefix(&format!("{COOKIE}="))
            .and_then(|r| r.split(';').next())
            .expect("session cookie")
            .to_owned()
    }
}

/// One request. `from` is the client's address as the proxy reports it.
struct Req<'a> {
    method: Method,
    path: &'a str,
    body: Option<Value>,
    session: Option<&'a str>,
    origin: Option<&'a str>,
    from: &'a str,
}

fn req<'a>(method: Method, path: &'a str) -> Req<'a> {
    Req {
        method,
        path,
        body: None,
        session: None,
        origin: Some(ORIGIN),
        from: "192.0.2.1",
    }
}

impl<'a> Req<'a> {
    fn json(mut self, v: Value) -> Self {
        self.body = Some(v);
        self
    }
    fn session(mut self, s: &'a str) -> Self {
        self.session = Some(s);
        self
    }
    fn origin(mut self, o: Option<&'a str>) -> Self {
        self.origin = o;
        self
    }
    fn from(mut self, ip: &'a str) -> Self {
        self.from = ip;
        self
    }
}

impl Site {
    async fn send(&self, r: Req<'_>) -> Answer {
        let mut b = Request::builder()
            .method(r.method)
            .uri(r.path)
            .header("x-forwarded-for", r.from);
        if let Some(o) = r.origin {
            b = b.header(header::ORIGIN, o);
        }
        if let Some(s) = r.session {
            b = b.header(header::COOKIE, format!("other=1; {COOKIE}={s}"));
        }
        let mut request = match r.body {
            Some(v) => b
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(v.to_string())),
            None => b.body(Body::empty()),
        }
        .expect("request");
        request
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40000))));
        let res = self.app.clone().oneshot(request).await.expect("response");
        let status = res.status();
        let headers = res.headers().clone();
        let set_cookie = headers
            .get(header::SET_COOKIE)
            .map(|v| v.to_str().expect("ascii").to_owned());
        let bytes = res.into_body().collect().await.expect("body").to_bytes();
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into()))
        };
        Answer {
            status,
            body,
            set_cookie,
            headers,
        }
    }

    async fn sign_up(&self, name: &str, email: &str) -> Answer {
        self.send(
            req(Method::POST, "/api/accounts")
                .json(json!({"name": name, "email": email, "password": PW})),
        )
        .await
    }

    fn token(&self, to: &str, path: &str) -> String {
        self.mail.last_token(to, path).expect("link sent")
    }

    /// Signs up and confirms; returns the session token.
    async fn member(&self, name: &str, email: &str) -> String {
        assert_eq!(self.sign_up(name, email).await.status, StatusCode::ACCEPTED);
        let t = self.token(email, mail::CONFIRM_PATH);
        let a = self
            .send(req(Method::POST, "/api/accounts/verify").json(json!({"token": t})))
            .await;
        assert_eq!(a.status, StatusCode::OK, "{}", a.body);
        a.session()
    }
}

// --- sign up and confirm ----------------------------------------------------------------------

#[tokio::test]
async fn sign_up_then_confirm_signs_in_with_a_host_only_secure_cookie() {
    let s = site();
    let a = s.sign_up("Nova", "nova@example.org").await;
    assert_eq!(a.status, StatusCode::ACCEPTED);
    assert_eq!(a.body, json!({"status": "check_email"}));
    assert!(
        a.set_cookie.is_none(),
        "no session before the address is confirmed"
    );

    let t = s.token("nova@example.org", mail::CONFIRM_PATH);
    let v = s
        .send(req(Method::POST, "/api/accounts/verify").json(json!({"token": t})))
        .await;
    assert_eq!(v.status, StatusCode::OK);
    assert_eq!(v.body["account"]["names"][0]["name"], "Nova");
    assert_eq!(v.body["account"]["email_verified"], true);
    let c = v.set_cookie.clone().expect("cookie");
    for part in [
        "__Host-fsid=",
        "Path=/",
        "HttpOnly",
        "SameSite=Lax",
        "Secure",
        "Max-Age=2592000",
    ] {
        assert!(c.contains(part), "{c} lacks {part}");
    }
    assert!(!c.contains("Domain="), "a __Host- cookie has no Domain");

    let me = s
        .send(req(Method::GET, "/api/me").session(&v.session()))
        .await;
    assert_eq!(me.status, StatusCode::OK);
    assert_eq!(me.body["email"], "nova@example.org");
    assert_eq!(
        me.headers.get(header::CACHE_CONTROL).expect("no-store"),
        "no-store"
    );
}

#[tokio::test]
async fn sign_in_before_confirming_says_so_and_a_used_link_is_refused() {
    let s = site();
    s.sign_up("Nova", "nova@example.org").await;
    let a = s
        .send(req(Method::POST, "/api/sessions").json(json!({"login": "Nova", "password": PW})))
        .await;
    assert_eq!(
        (a.status, a.code()),
        (StatusCode::FORBIDDEN, "email_not_verified")
    );

    let t = s.token("nova@example.org", mail::CONFIRM_PATH);
    s.send(req(Method::POST, "/api/accounts/verify").json(json!({"token": t})))
        .await;
    let again = s
        .send(req(Method::POST, "/api/accounts/verify").json(json!({"token": t})))
        .await;
    assert_eq!(
        (again.status, again.code()),
        (StatusCode::BAD_REQUEST, "invalid_token")
    );

    let a = s
        .send(req(Method::POST, "/api/sessions").json(json!({"login": "nova", "password": PW})))
        .await;
    assert_eq!(a.status, StatusCode::OK);
    assert!(a.set_cookie.is_some());
}

#[tokio::test]
async fn resend_answers_the_same_for_any_address() {
    let s = site();
    s.sign_up("Nova", "nova@example.org").await;
    for email in ["nova@example.org", "nobody@example.org"] {
        let a = s
            .send(req(Method::POST, "/api/accounts/verify/resend").json(json!({"email": email})))
            .await;
        assert_eq!(
            (a.status, a.body.clone()),
            (StatusCode::ACCEPTED, json!({"status": "check_email"}))
        );
    }
    assert_eq!(
        s.mail.sent().len(),
        2,
        "one at sign-up, one resent; none to the unknown address"
    );
}

#[tokio::test]
async fn invalid_fields_get_a_reason() {
    let s = site();
    let cases = [
        (
            json!({"name": "x", "email": "a@example.org", "password": PW}),
            "invalid_name",
        ),
        (
            json!({"name": "Nova", "email": "nope", "password": PW}),
            "invalid_email",
        ),
        (
            json!({"name": "Nova", "email": "a@example.org", "password": "short"}),
            "invalid_password",
        ),
    ];
    for (body, code) in cases {
        let a = s.send(req(Method::POST, "/api/accounts").json(body)).await;
        assert_eq!(
            (a.status, a.code()),
            (StatusCode::UNPROCESSABLE_ENTITY, code)
        );
        assert!(
            !a.body["error"]["message"]
                .as_str()
                .expect("message")
                .is_empty()
        );
    }
    let a =
        s.send(req(Method::POST, "/api/accounts").json(
            json!({"name": "Nova", "email": "a@example.org", "password": PW, "admin": true}),
        ))
        .await;
    assert_eq!(
        (a.status, a.code()),
        (StatusCode::BAD_REQUEST, "bad_request")
    );
}

// --- duplicates -------------------------------------------------------------------------------

#[tokio::test]
async fn duplicate_names_are_refused_in_any_case_and_duplicate_addresses_look_like_success() {
    let s = site();
    s.member("Red Five", "a@example.org").await;
    let a = s.sign_up("RED FIVE", "b@example.org").await;
    assert_eq!((a.status, a.code()), (StatusCode::CONFLICT, "name_taken"));

    let before = s.mail.sent().len();
    let a = s.sign_up("Gold Leader", "A@Example.org").await;
    assert_eq!(
        (a.status, a.body.clone()),
        (StatusCode::ACCEPTED, json!({"status": "check_email"}))
    );
    let sent = s.mail.sent();
    assert_eq!(sent.len(), before + 1);
    assert_eq!(
        sent.last().expect("notice").subject,
        "You already have an account"
    );
}

#[tokio::test]
async fn several_names_per_account_and_no_name_twice() {
    let s = site();
    let nova = s.member("Nova", "nova@example.org").await;
    let vega = s.member("Vega", "vega@example.org").await;

    let a = s
        .send(
            req(Method::POST, "/api/me/names")
                .session(&nova)
                .json(json!({"name": "Comet"})),
        )
        .await;
    assert_eq!(a.status, StatusCode::OK);
    let names: Vec<&str> = a.body["names"]
        .as_array()
        .expect("names")
        .iter()
        .map(|n| n["name"].as_str().expect("n"))
        .collect();
    assert_eq!(names, ["Nova", "Comet"]);

    let a = s
        .send(
            req(Method::POST, "/api/me/names")
                .session(&vega)
                .json(json!({"name": "comet"})),
        )
        .await;
    assert_eq!((a.status, a.code()), (StatusCode::CONFLICT, "name_taken"));

    let a = s
        .send(req(Method::POST, "/api/sessions").json(json!({"login": "Comet", "password": PW})))
        .await;
    assert_eq!(a.status, StatusCode::OK, "sign in with the second name");

    let a = s
        .send(req(Method::DELETE, "/api/me/names/Comet").session(&nova))
        .await;
    assert_eq!(a.status, StatusCode::OK);
    assert_eq!(a.body["names"].as_array().expect("names").len(), 1);
    let a = s
        .send(req(Method::DELETE, "/api/me/names/Nova").session(&nova))
        .await;
    assert_eq!((a.status, a.code()), (StatusCode::CONFLICT, "last_name"));
    let a = s
        .send(req(Method::DELETE, "/api/me/names/Vega").session(&nova))
        .await;
    assert_eq!(
        (a.status, a.code()),
        (StatusCode::NOT_FOUND, "not_your_name")
    );
}

// --- reset ------------------------------------------------------------------------------------

#[tokio::test]
async fn reset_by_email_link_replaces_the_password_and_ends_old_sessions() {
    let s = site();
    let old = s.member("Nova", "nova@example.org").await;
    for email in ["nova@example.org", "nobody@example.org"] {
        let a = s
            .send(req(Method::POST, "/api/password/forgot").json(json!({"email": email})))
            .await;
        assert_eq!(a.status, StatusCode::ACCEPTED, "same answer for {email}");
    }
    let t = s.token("nova@example.org", mail::RESET_PATH);
    let a = s
        .send(
            req(Method::POST, "/api/password/reset")
                .json(json!({"token": t, "password": "battery staple"})),
        )
        .await;
    assert_eq!(a.status, StatusCode::OK);
    let fresh = a.session();

    assert_eq!(
        s.send(req(Method::GET, "/api/me").session(&old))
            .await
            .status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        s.send(req(Method::GET, "/api/me").session(&fresh))
            .await
            .status,
        StatusCode::OK
    );
    let a = s
        .send(req(Method::POST, "/api/sessions").json(json!({"login": "Nova", "password": PW})))
        .await;
    assert_eq!(
        (a.status, a.code()),
        (StatusCode::UNAUTHORIZED, "wrong_credentials")
    );
    let a = s
        .send(
            req(Method::POST, "/api/password/reset")
                .json(json!({"token": t, "password": "other password"})),
        )
        .await;
    assert_eq!(a.code(), "invalid_token", "a reset link works once");
}

#[tokio::test]
async fn forgot_takes_a_pilot_name_and_mails_the_accounts_address() {
    let s = site();
    s.member("Nova", "nova@example.org").await;
    let before = s.mail.sent().len();
    // Unknown names, a known name in any case, and an address all get the same answer.
    for login in [
        "Nobody",
        "nova",
        " Nova ",
        "nova@example.org",
        "nobody@example.org",
    ] {
        let a = s
            .send(req(Method::POST, "/api/password/forgot").json(json!({"login": login})))
            .await;
        assert_eq!(
            (a.status, a.body.clone()),
            (StatusCode::ACCEPTED, json!({"status": "check_email"})),
            "same answer for {login:?}"
        );
    }
    let sent = s.mail.sent();
    assert_eq!(
        sent.len() - before,
        3,
        "one link per request that names Nova's account"
    );
    assert!(sent[before..].iter().all(|m| m.to == "nova@example.org"));
    let t = s.token("nova@example.org", mail::RESET_PATH);
    let a = s
        .send(
            req(Method::POST, "/api/password/reset")
                .json(json!({"token": t, "password": "battery staple"})),
        )
        .await;
    assert_eq!(a.status, StatusCode::OK);
}

#[tokio::test]
async fn forgot_wants_a_login_or_an_email_but_not_both() {
    let s = site();
    for body in [
        json!({}),
        json!({"login": "Nova", "email": "nova@example.org"}),
        json!({"name": "Nova"}),
    ] {
        let a = s
            .send(req(Method::POST, "/api/password/forgot").json(body.clone()))
            .await;
        assert_eq!(
            (a.status, a.code()),
            (StatusCode::BAD_REQUEST, "bad_request"),
            "{body}"
        );
    }
    for (login, code) in [
        ("No", "invalid_name"),
        ("a name far too long for a pilot", "invalid_name"),
        ("nope@", "invalid_email"),
    ] {
        let a = s
            .send(req(Method::POST, "/api/password/forgot").json(json!({"login": login})))
            .await;
        assert_eq!(
            (a.status, a.code()),
            (StatusCode::UNPROCESSABLE_ENTITY, code),
            "{login}"
        );
    }
}

#[tokio::test]
async fn an_expired_reset_link_is_refused() {
    let s = site();
    s.member("Nova", "nova@example.org").await;
    s.send(req(Method::POST, "/api/password/forgot").json(json!({"email": "nova@example.org"})))
        .await;
    let t = s.token("nova@example.org", mail::RESET_PATH);
    s.clock.advance(site_accounts::RESET_MINUTES * 60);
    let a = s
        .send(
            req(Method::POST, "/api/password/reset")
                .json(json!({"token": t, "password": "battery staple"})),
        )
        .await;
    assert_eq!(
        (a.status, a.code()),
        (StatusCode::BAD_REQUEST, "invalid_token")
    );
}

#[tokio::test]
async fn change_password_needs_the_current_one() {
    let s = site();
    let nova = s.member("Nova", "nova@example.org").await;
    let a = s
        .send(
            req(Method::POST, "/api/me/password")
                .session(&nova)
                .json(json!({"current": "nope nope", "new": "battery staple"})),
        )
        .await;
    assert_eq!(
        (a.status, a.code()),
        (StatusCode::UNAUTHORIZED, "wrong_credentials")
    );
    let a = s
        .send(
            req(Method::POST, "/api/me/password")
                .session(&nova)
                .json(json!({"current": PW, "new": "battery staple"})),
        )
        .await;
    assert_eq!(a.status, StatusCode::NO_CONTENT);
}

// --- sessions ---------------------------------------------------------------------------------

#[tokio::test]
async fn sign_out_ends_the_session_and_clears_the_cookie() {
    let s = site();
    let nova = s.member("Nova", "nova@example.org").await;
    let a = s
        .send(req(Method::DELETE, "/api/sessions/current").session(&nova))
        .await;
    assert_eq!(a.status, StatusCode::NO_CONTENT);
    assert!(a.set_cookie.expect("cleared").contains("Max-Age=0"));
    let me = s.send(req(Method::GET, "/api/me").session(&nova)).await;
    assert_eq!(
        (me.status, me.code()),
        (StatusCode::UNAUTHORIZED, "not_signed_in")
    );
    let me = s.send(req(Method::GET, "/api/me")).await;
    assert_eq!(me.code(), "not_signed_in");
}

// --- rate limits ------------------------------------------------------------------------------

#[tokio::test]
async fn sign_ups_are_limited_per_client_address_and_typos_are_free() {
    let s = site_with(|rl| {
        rl.with_limit(
            Scope::SignUpIp,
            Limit {
                burst: 2,
                per_secs: 3600,
            },
        )
    });
    for _ in 0..5 {
        let a = s
            .send(
                req(Method::POST, "/api/accounts")
                    .json(json!({"name": "x", "email": "a@example.org", "password": PW})),
            )
            .await;
        assert_eq!(a.code(), "invalid_name", "a refused sign-up does not count");
    }
    assert_eq!(
        s.sign_up("Pilot1", "p1@example.org").await.status,
        StatusCode::ACCEPTED
    );
    assert_eq!(
        s.sign_up("Pilot2", "p2@example.org").await.status,
        StatusCode::ACCEPTED
    );
    let a = s.sign_up("Pilot3", "p3@example.org").await;
    assert_eq!(
        (a.status, a.code()),
        (StatusCode::TOO_MANY_REQUESTS, "rate_limited")
    );
    assert_eq!(
        a.headers.get(header::RETRY_AFTER).expect("Retry-After"),
        "1800"
    );

    let other = s
        .send(
            req(Method::POST, "/api/accounts")
                .from("198.51.100.7")
                .json(json!({"name": "Pilot3", "email": "p3@example.org", "password": PW})),
        )
        .await;
    assert_eq!(
        other.status,
        StatusCode::ACCEPTED,
        "another address has its own bucket"
    );

    s.clock.advance(1800);
    assert_eq!(
        s.sign_up("Pilot4", "p4@example.org").await.status,
        StatusCode::ACCEPTED,
        "refilled"
    );
}

#[tokio::test]
async fn failed_sign_ins_are_limited_per_account_and_client_address() {
    let s = site_with(|rl| {
        rl.with_limit(
            Scope::SignInAccount,
            Limit {
                burst: 3,
                per_secs: 900,
            },
        )
    });
    s.member("Nova", "nova@example.org").await;
    let n = s.member("Vega", "vega@example.org").await;
    let a = s
        .send(
            req(Method::POST, "/api/me/names")
                .session(&n)
                .json(json!({"name": "Vega Two"})),
        )
        .await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);

    // A stranger guesses at Vega by one name, the other name and the email address: one bucket.
    let stranger = "203.0.113.7";
    for login in ["Vega", "vega two", "VEGA@example.org"] {
        let a = s
            .send(
                req(Method::POST, "/api/sessions")
                    .from(stranger)
                    .json(json!({"login": login, "password": "wrong password"})),
            )
            .await;
        assert_eq!(a.code(), "wrong_credentials", "{login}");
    }
    for login in ["Vega", "Vega Two", "vega@example.org"] {
        let a = s
            .send(
                req(Method::POST, "/api/sessions")
                    .from(stranger)
                    .json(json!({"login": login, "password": PW})),
            )
            .await;
        assert_eq!(
            (a.status, a.code()),
            (StatusCode::TOO_MANY_REQUESTS, "rate_limited"),
            "{login}: even the right password waits, from the stranger's address"
        );
    }

    // The owner, from their own address, is not locked out by any of it.
    let a = s
        .send(
            req(Method::POST, "/api/sessions")
                .from("198.51.100.20")
                .json(json!({"login": "Vega", "password": PW})),
        )
        .await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);

    // And the stranger's address is held back for Vega only.
    let a = s
        .send(
            req(Method::POST, "/api/sessions")
                .from(stranger)
                .json(json!({"login": "Nova", "password": PW})),
        )
        .await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
}

#[tokio::test]
async fn failed_sign_ins_at_unknown_logins_are_limited_too() {
    let s = site_with(|rl| {
        rl.with_limit(
            Scope::SignInAccount,
            Limit {
                burst: 2,
                per_secs: 900,
            },
        )
    });
    for want in ["wrong_credentials", "wrong_credentials", "rate_limited"] {
        let a = s
            .send(
                req(Method::POST, "/api/sessions")
                    .json(json!({"login": "Nobody", "password": "wrong password"})),
            )
            .await;
        assert_eq!(a.code(), want);
    }
}

#[tokio::test]
async fn successful_sign_ins_do_not_lock_a_login() {
    let s = site_with(|rl| {
        rl.with_limit(
            Scope::SignInAccount,
            Limit {
                burst: 2,
                per_secs: 900,
            },
        )
    });
    s.member("Nova", "nova@example.org").await;
    for _ in 0..5 {
        let a = s
            .send(req(Method::POST, "/api/sessions").json(json!({"login": "Nova", "password": PW})))
            .await;
        assert_eq!(a.status, StatusCode::OK);
    }
}

#[tokio::test]
async fn reset_emails_are_limited_per_address() {
    let s = site();
    s.member("Nova", "nova@example.org").await;
    // The confirmation email at sign-up was the first to this address.
    let limit = Scope::MailAddress.default_limit().burst;
    for i in 1..limit {
        let ip = format!("203.0.113.{i}");
        let a = s
            .send(
                req(Method::POST, "/api/password/forgot")
                    .from(&ip)
                    .json(json!({"email": "nova@example.org"})),
            )
            .await;
        assert_eq!(a.status, StatusCode::ACCEPTED);
    }
    let a = s
        .send(
            req(Method::POST, "/api/password/forgot")
                .from("203.0.113.200")
                .json(json!({"email": "NOVA@example.org"})),
        )
        .await;
    assert_eq!(
        (a.status, a.code()),
        (StatusCode::TOO_MANY_REQUESTS, "rate_limited")
    );
}

#[tokio::test]
async fn reset_emails_are_limited_per_pilot_name_known_or_not() {
    let s = site();
    s.member("Nova", "nova@example.org").await;
    let limit = Scope::MailName.default_limit().burst;
    // A known name and an unknown one trip the limit at the same point, so the limit says
    // nothing about which names exist.
    for name in ["Nova", "Nobody"] {
        for i in 0..limit {
            let ip = format!("203.0.113.{i}");
            let a = s
                .send(
                    req(Method::POST, "/api/password/forgot")
                        .from(&ip)
                        .json(json!({"login": name})),
                )
                .await;
            assert_eq!(a.status, StatusCode::ACCEPTED, "{name} #{i}");
        }
        let a = s
            .send(
                req(Method::POST, "/api/password/forgot")
                    .from("203.0.113.200")
                    .json(json!({"login": name.to_uppercase()})),
            )
            .await;
        assert_eq!(
            (a.status, a.code()),
            (StatusCode::TOO_MANY_REQUESTS, "rate_limited"),
            "{name}"
        );
    }
    // The name's bucket is its own: the address can still ask (its first since sign-up).
    let a = s
        .send(
            req(Method::POST, "/api/password/forgot")
                .from("203.0.113.201")
                .json(json!({"email": "nova@example.org"})),
        )
        .await;
    assert_eq!(a.status, StatusCode::ACCEPTED);
}

#[tokio::test]
async fn token_guessing_is_limited_per_client_address() {
    let s = site_with(|rl| {
        rl.with_limit(
            Scope::TokenIp,
            Limit {
                burst: 3,
                per_secs: 900,
            },
        )
    });
    for _ in 0..3 {
        let a = s
            .send(req(Method::POST, "/api/accounts/verify").json(json!({"token": "guess"})))
            .await;
        assert_eq!(a.code(), "invalid_token");
    }
    let a = s
        .send(
            req(Method::POST, "/api/password/reset")
                .json(json!({"token": "guess", "password": "battery staple"})),
        )
        .await;
    assert_eq!(
        (a.status, a.code()),
        (StatusCode::TOO_MANY_REQUESTS, "rate_limited")
    );
}

#[tokio::test]
async fn ipv6_clients_in_one_64_share_a_bucket() {
    let s = site_with(|rl| {
        rl.with_limit(
            Scope::TokenIp,
            Limit {
                burst: 1,
                per_secs: 900,
            },
        )
    });
    let a = s
        .send(
            req(Method::POST, "/api/accounts/verify")
                .from("2001:db8:1:2::1")
                .json(json!({"token": "guess"})),
        )
        .await;
    assert_eq!(a.code(), "invalid_token");
    let a = s
        .send(
            req(Method::POST, "/api/accounts/verify")
                .from("2001:db8:1:2:ffff::9")
                .json(json!({"token": "guess"})),
        )
        .await;
    assert_eq!(a.code(), "rate_limited");
}

// --- cross-site requests ----------------------------------------------------------------------

#[tokio::test]
async fn changes_from_another_site_are_refused() {
    let s = site();
    let nova = s.member("Nova", "nova@example.org").await;
    let a = s
        .send(
            req(Method::POST, "/api/me/names")
                .session(&nova)
                .origin(Some("https://evil.example"))
                .json(json!({"name": "Stolen"})),
        )
        .await;
    assert_eq!((a.status, a.code()), (StatusCode::FORBIDDEN, "bad_origin"));
    // No Origin (curl, server-to-server) is allowed; reads are never checked.
    let a = s
        .send(
            req(Method::POST, "/api/me/names")
                .session(&nova)
                .origin(None)
                .json(json!({"name": "Mine"})),
        )
        .await;
    assert_eq!(a.status, StatusCode::OK);
    let a = s
        .send(
            req(Method::GET, "/api/me")
                .session(&nova)
                .origin(Some("https://evil.example")),
        )
        .await;
    assert_eq!(a.status, StatusCode::OK);
}

#[tokio::test]
async fn health_and_unknown_paths() {
    let s = site();
    let a = s.send(req(Method::GET, "/api/health")).await;
    assert_eq!(
        (a.status, a.body["ok"].clone()),
        (StatusCode::OK, json!(true))
    );
    let a = s.send(req(Method::GET, "/api/nothing")).await;
    assert_eq!((a.status, a.code()), (StatusCode::NOT_FOUND, "not_found"));
}

// --- game pass --------------------------------------------------------------------------------

#[tokio::test]
async fn a_game_pass_is_issued_for_a_name_the_account_holds() {
    let s = site();
    let nova = s.member("Nova", "nova@example.org").await;
    s.member("Vega", "vega@example.org").await;

    let a = s
        .send(
            req(Method::POST, "/api/me/game-pass")
                .session(&nova)
                .json(json!({"name": "nova"})),
        )
        .await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    assert_eq!(a.body["name"], "Nova");
    assert_eq!(a.body["pass"].as_str().expect("pass").len(), 22);
    assert_eq!(a.body["expires_at"], 1_800_000_000 + 60);

    let a = s
        .send(
            req(Method::POST, "/api/me/game-pass")
                .session(&nova)
                .json(json!({"name": "Vega"})),
        )
        .await;
    assert_eq!(
        (a.status, a.code()),
        (StatusCode::NOT_FOUND, "not_your_name")
    );
    let a = s
        .send(req(Method::POST, "/api/me/game-pass").json(json!({"name": "Nova"})))
        .await;
    assert_eq!(a.status, StatusCode::UNAUTHORIZED);
    let a = s
        .send(
            req(Method::POST, "/api/me/game-pass")
                .session(&nova)
                .origin(Some("https://elsewhere.example.org"))
                .json(json!({"name": "Nova"})),
        )
        .await;
    assert_eq!(
        a.status,
        StatusCode::FORBIDDEN,
        "other sites can't ask for one"
    );
}

// --- accounts without an email address ----------------------------------------------------------

#[tokio::test]
async fn signing_up_without_an_email_signs_in_at_once() {
    let s = site();
    for body in [
        json!({"name": "Nova", "password": PW}),
        json!({"name": "Vega", "email": null, "password": PW}),
    ] {
        let a = s
            .send(req(Method::POST, "/api/accounts").json(body.clone()))
            .await;
        assert_eq!(a.status, StatusCode::OK, "{body}: {}", a.body);
        assert_eq!(a.body["account"]["email"], Value::Null);
        assert_eq!(a.body["account"]["email_verified"], json!(false));
        let me = s
            .send(req(Method::GET, "/api/me").session(&a.session()))
            .await;
        assert_eq!(me.status, StatusCode::OK);
    }
    assert!(s.mail.sent().is_empty());
    // An empty address is a mistake, not "no address".
    let a = s
        .send(
            req(Method::POST, "/api/accounts")
                .json(json!({"name": "Rigel", "email": "", "password": PW})),
        )
        .await;
    assert_eq!(
        (a.status, a.code()),
        (StatusCode::UNPROCESSABLE_ENTITY, "invalid_email")
    );
    // The name rules hold, and a taken name is said plainly.
    let a = s
        .send(req(Method::POST, "/api/accounts").json(json!({"name": "nova", "password": PW})))
        .await;
    assert_eq!((a.status, a.code()), (StatusCode::CONFLICT, "name_taken"));
    for name in ["Guest", "Wobbly Comet", "comet 417"] {
        let a = s
            .send(req(Method::POST, "/api/accounts").json(json!({"name": name, "password": PW})))
            .await;
        assert_eq!(a.code(), "invalid_name", "{name}");
    }
}

#[tokio::test]
async fn sign_ups_without_an_email_count_against_the_client_address() {
    let s = site_with(|rl| {
        rl.with_limit(
            Scope::SignUpIp,
            Limit {
                burst: 2,
                per_secs: 3600,
            },
        )
    });
    for name in ["Pilot1", "Pilot2"] {
        let a = s
            .send(req(Method::POST, "/api/accounts").json(json!({"name": name, "password": PW})))
            .await;
        assert_eq!(a.status, StatusCode::OK);
    }
    let a = s
        .send(req(Method::POST, "/api/accounts").json(json!({"name": "Pilot3", "password": PW})))
        .await;
    assert_eq!(
        (a.status, a.code()),
        (StatusCode::TOO_MANY_REQUESTS, "rate_limited")
    );
}

#[tokio::test]
async fn an_email_can_be_added_later_and_confirmed() {
    let s = site();
    let a = s
        .send(req(Method::POST, "/api/accounts").json(json!({"name": "Nova", "password": PW})))
        .await;
    let nova = a.session();
    let no_session = s
        .send(
            req(Method::POST, "/api/me/email")
                .json(json!({"email": "nova@example.org", "current": PW})),
        )
        .await;
    assert_eq!(no_session.status, StatusCode::UNAUTHORIZED);
    let bad = s
        .send(
            req(Method::POST, "/api/me/email")
                .session(&nova)
                .json(json!({"email": "nope", "current": PW})),
        )
        .await;
    assert_eq!(bad.code(), "invalid_email");
    let wrong = s
        .send(
            req(Method::POST, "/api/me/email")
                .session(&nova)
                .json(json!({"email": "nova@example.org", "current": "nope nope"})),
        )
        .await;
    assert_eq!(
        (wrong.status, wrong.code()),
        (StatusCode::UNAUTHORIZED, "wrong_credentials")
    );
    assert!(
        s.mail.sent().is_empty(),
        "nothing is sent without the password"
    );
    let a = s
        .send(
            req(Method::POST, "/api/me/email")
                .session(&nova)
                .json(json!({"email": "nova@example.org", "current": PW})),
        )
        .await;
    assert_eq!(
        (a.status, a.body.clone()),
        (StatusCode::ACCEPTED, json!({"status": "check_email"}))
    );
    let t = s.token("nova@example.org", mail::CONFIRM_PATH);
    let v = s
        .send(req(Method::POST, "/api/accounts/verify").json(json!({"token": t})))
        .await;
    assert_eq!(v.status, StatusCode::OK);
    assert_eq!(v.body["account"]["email"], json!("nova@example.org"));
    assert_eq!(v.body["account"]["email_verified"], json!(true));
    let again = s
        .send(
            req(Method::POST, "/api/me/email")
                .session(&nova)
                .json(json!({"email": "other@example.org", "current": PW})),
        )
        .await;
    assert_eq!(
        (again.status, again.code()),
        (StatusCode::CONFLICT, "email_set")
    );
}

#[tokio::test]
async fn adding_a_registered_address_gets_the_same_answer() {
    let s = site();
    s.member("Vega", "vega@example.org").await;
    let a = s
        .send(req(Method::POST, "/api/accounts").json(json!({"name": "Nova", "password": PW})))
        .await;
    let nova = a.session();
    let a = s
        .send(
            req(Method::POST, "/api/me/email")
                .session(&nova)
                .json(json!({"email": "vega@example.org", "current": PW})),
        )
        .await;
    assert_eq!(
        (a.status, a.body.clone()),
        (StatusCode::ACCEPTED, json!({"status": "check_email"}))
    );
    let me = s.send(req(Method::GET, "/api/me").session(&nova)).await;
    assert_eq!(me.body["email"], Value::Null);
}
