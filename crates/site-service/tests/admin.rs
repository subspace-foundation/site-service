//! The admin role, set in the admin file only, and the admin pages: a signed-in admin gets a
//! page; anyone else (signed out, a normal account, an admin since removed) gets the same 404 as
//! a path that does not exist. Admin is by account id: a listed pilot name counts for the
//! account that held it when the file was read, and for no one else.

use std::io::Write;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use site_accounts::{Accounts, ManualClock, MemoryMailer, mail};
use site_service::admin::Admins;
use site_service::ratelimit::RateLimiter;
use site_service::{AppState, router};
use tower::ServiceExt;

const ORIGIN: &str = "https://example.org";
const PW: &str = "correct horse";
const COOKIE: &str = "__Host-fsid";
const GUIDE: &str = "<h1>Running the site</h1>\n<p>Invented guide text.</p>\n";

static NEXT: AtomicU64 = AtomicU64::new(0);

/// A folder for one test's admin file and pages, removed afterwards.
struct Dir(PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Site {
    app: Router,
    state: AppState,
    clock: Arc<ManualClock>,
    mail: Arc<MemoryMailer>,
    admins: Arc<Admins>,
    dir: Dir,
}

impl Site {
    /// A site whose admin file is empty (no account exists yet to name), with the page
    /// `running-the-site`. Tests make accounts, then [`Site::set`] the file.
    fn new() -> Self {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("site-admin-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("pages")).expect("dir");
        std::fs::write(dir.join("admins"), "# no admins yet\n").expect("admins");
        std::fs::write(dir.join("pages/running-the-site.html"), GUIDE).expect("page");
        let clock = Arc::new(ManualClock::at(1_800_000_000));
        let mail = Arc::new(MemoryMailer::new());
        let accounts = Accounts::in_memory(ORIGIN, clock.clone(), mail.clone()).expect("accounts");
        let admins = Arc::new(Admins::load(&dir.join("admins"), &accounts).expect("admin file"));
        let state = AppState::new(
            accounts,
            RateLimiter::new(clock.clone()),
            clock.clone(),
            ORIGIN,
            true,
            true,
        )
        .with_admins(admins.clone())
        .with_admin_pages(dir.join("pages"));
        Self {
            app: router(state.clone()),
            state,
            clock,
            mail,
            admins,
            dir: Dir(dir),
        }
    }

    fn set_admins(&self, text: &str) {
        std::fs::write(self.dir.0.join("admins"), text).expect("admins");
    }

    fn reload(&self) -> Result<usize, String> {
        self.admins.reload(self.state.accounts())
    }

    /// Writes the admin file and reloads it, which must succeed.
    fn set(&self, text: &str) {
        self.set_admins(text);
        self.reload().expect("reload");
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        session: Option<&str>,
    ) -> (StatusCode, Value, axum::http::HeaderMap, Option<String>) {
        let mut b = Request::builder()
            .method(method)
            .uri(path)
            .header("x-forwarded-for", "192.0.2.1")
            .header(header::ORIGIN, ORIGIN);
        if let Some(s) = session {
            b = b.header(header::COOKIE, format!("{COOKIE}={s}"));
        }
        let mut request = match body {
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
        let cookie = headers
            .get(header::SET_COOKIE)
            .and_then(|v| v.to_str().ok())
            .and_then(|c| c.strip_prefix(&format!("{COOKIE}=")))
            .and_then(|r| r.split(';').next())
            .map(str::to_owned);
        let bytes = res.into_body().collect().await.expect("body").to_bytes();
        let body = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into()));
        (status, body, headers, cookie)
    }

    /// A confirmed, signed-in account: its session and id.
    async fn member(&self, name: &str, email: &str) -> (String, i64) {
        let (status, ..) = self
            .send(
                Method::POST,
                "/api/accounts",
                Some(json!({"name": name, "email": email, "password": PW})),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let t = self
            .mail
            .last_token(email, mail::CONFIRM_PATH)
            .expect("link");
        let (status, body, _, cookie) = self
            .send(
                Method::POST,
                "/api/accounts/verify",
                Some(json!({"token": t})),
                None,
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        (
            cookie.expect("session"),
            body["account"]["id"].as_i64().expect("id"),
        )
    }

    async fn page(&self, session: Option<&str>) -> (StatusCode, Value, axum::http::HeaderMap) {
        let (s, b, h, _) = self
            .send(
                Method::GET,
                "/api/admin/pages/running-the-site",
                None,
                session,
            )
            .await;
        (s, b, h)
    }

    /// The answer to a path that does not exist, to compare refusals with.
    async fn missing(&self, session: Option<&str>) -> (StatusCode, Value) {
        let (s, b, ..) = self
            .send(Method::GET, "/api/no-such-path", None, session)
            .await;
        (s, b)
    }

    async fn is_admin(&self, session: &str) -> Value {
        let (s, b, ..) = self.send(Method::GET, "/api/me", None, Some(session)).await;
        assert_eq!(s, StatusCode::OK, "{b}");
        b["admin"].clone()
    }
}

#[tokio::test]
async fn only_a_configured_admin_gets_the_page_everyone_else_a_plain_404() {
    let s = Site::new();
    let (admin, _) = s.member("Vega", "vega@example.org").await;
    let (normal, _) = s.member("Nova", "nova@example.org").await;
    s.set("# the site's admins\nVega\n");

    let (status, body, headers) = s.page(Some(&admin)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, Value::String(GUIDE.into()));
    assert!(
        headers[header::CONTENT_TYPE]
            .to_str()
            .expect("type")
            .starts_with("text/html")
    );
    assert_eq!(headers[header::CACHE_CONTROL], "no-store");

    for (who, session) in [
        ("signed out", None),
        ("a normal account", Some(normal.as_str())),
        ("a session that is no longer good", Some("not-a-session")),
    ] {
        let (status, body, _) = s.page(session).await;
        assert_eq!(
            (status, body),
            s.missing(session).await,
            "{who}: the same answer as a path that does not exist"
        );
    }
    assert_eq!(s.is_admin(&admin).await, true);
    assert_eq!(s.is_admin(&normal).await, false);
}

#[tokio::test]
async fn an_admin_may_be_listed_by_account_id_and_names_match_without_case() {
    let s = Site::new();
    let (by_id, id) = s.member("Orion", "orion@example.org").await;
    let (by_name, _) = s.member("Lyra Star", "lyra@example.org").await;
    // an all-digit line is an account id; any other is a pilot name, in any case
    s.set(&format!("{id}\nlyra star\n"));
    assert_eq!(s.page(Some(&by_id)).await.0, StatusCode::OK);
    assert_eq!(s.page(Some(&by_name)).await.0, StatusCode::OK);
}

#[tokio::test]
async fn a_reload_picks_up_admins_added_and_removed() {
    let s = Site::new();
    let (vega, _) = s.member("Vega", "vega@example.org").await;
    let (nova, _) = s.member("Nova", "nova@example.org").await;
    s.set("Vega\n");
    assert_eq!(s.page(Some(&nova)).await.0, StatusCode::NOT_FOUND);
    // until the reload, the file's new text changes nothing
    s.set_admins("Nova\n");
    assert_eq!(s.page(Some(&vega)).await.0, StatusCode::OK);
    assert_eq!(s.reload(), Ok(1));
    assert_eq!(s.page(Some(&nova)).await.0, StatusCode::OK);
    // the removed admin, still signed in, gets the plain 404
    let (status, body, _) = s.page(Some(&vega)).await;
    assert_eq!((status, body), s.missing(Some(&vega)).await);
    assert_eq!(s.is_admin(&vega).await, false);
    assert_eq!(s.is_admin(&nova).await, true);
}

#[tokio::test]
async fn a_bad_admin_file_is_refused_and_a_reload_keeps_the_last_good_list() {
    let s = Site::new();
    let (vega, _) = s.member("Vega", "vega@example.org").await;
    s.set("Vega\n");
    s.set_admins("Vega\nnot/a name\n");
    let e = s.reload().expect_err("refused");
    assert!(e.contains("line 2"), "{e}");
    assert_eq!(s.page(Some(&vega)).await.0, StatusCode::OK, "unchanged");
    std::fs::remove_file(s.dir.0.join("admins")).expect("rm");
    assert!(s.reload().is_err());
    assert_eq!(s.page(Some(&vega)).await.0, StatusCode::OK, "unchanged");
    // and at start a bad file stops the service
    let bad = s.dir.0.join("bad");
    std::fs::write(&bad, "\u{1}\n").expect("bad");
    assert!(Admins::load(&bad, s.state.accounts()).is_err());
}

#[tokio::test]
async fn an_admin_gets_404_for_a_page_that_is_not_there() {
    let s = Site::new();
    let (vega, _) = s.member("Vega", "vega@example.org").await;
    s.set("Vega\n");
    for path in [
        "/api/admin/pages/no-such-page",
        "/api/admin/pages/..%2Fadmins",
        "/api/admin/pages/Running-The-Site",
        "/api/admin/pages/running-the-site.html",
    ] {
        let (status, ..) = s.send(Method::GET, path, None, Some(&vega)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn a_site_without_an_admin_file_has_no_admins() {
    let clock = Arc::new(ManualClock::at(1_800_000_000));
    let mail = Arc::new(MemoryMailer::new());
    let accounts = Accounts::in_memory(ORIGIN, clock.clone(), mail.clone()).expect("accounts");
    let state = AppState::new(
        accounts,
        RateLimiter::new(clock.clone()),
        clock.clone(),
        ORIGIN,
        true,
        true,
    );
    let s = Site {
        app: router(state.clone()),
        state,
        clock,
        mail,
        admins: Arc::new(Admins::none()),
        dir: Dir(std::env::temp_dir().join("site-admin-none-unused")),
    };
    let (session, _) = s.member("Vega", "vega@example.org").await;
    assert_eq!(s.is_admin(&session).await, false);
    assert_eq!(s.page(Some(&session)).await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_listed_name_nobody_holds_is_refused_and_signing_it_up_makes_no_admin() {
    let s = Site::new();
    let (vega, _) = s.member("Vega", "vega@example.org").await;
    s.set("Vega\n");
    s.set_admins("Vega\nGhost\n");
    let e = s.reload().expect_err("an unheld name is refused");
    assert!(e.contains("line 2") && e.contains("Ghost"), "{e}");
    // whoever signs the name up afterwards is not an admin: the list was kept as it was
    let (ghost, _) = s.member("Ghost", "ghost@example.org").await;
    assert_eq!(s.page(Some(&ghost)).await.0, StatusCode::NOT_FOUND);
    assert_eq!(s.is_admin(&ghost).await, false);
    assert_eq!(s.page(Some(&vega)).await.0, StatusCode::OK);
    // and at start such a file stops the service
    let bad = s.dir.0.join("unheld");
    std::fs::write(&bad, "Nobody Here\n").expect("file");
    let e = Admins::load(&bad, s.state.accounts()).expect_err("refused");
    assert!(e.contains("no account holds"), "{e}");
}

#[tokio::test]
async fn a_name_released_and_taken_by_another_account_makes_no_one_else_admin() {
    let s = Site::new();
    let (vega, vega_id) = s.member("Vega", "vega@example.org").await;
    s.set("Vega\n");
    // Vega takes a new name and lets "Vega" go
    let (st, b, ..) = s
        .send(
            Method::POST,
            "/api/me/names",
            Some(json!({"name": "Altair"})),
            Some(&vega),
        )
        .await;
    assert!(st.is_success(), "{b}");
    let (st, b, ..) = s
        .send(Method::DELETE, "/api/me/names/Vega", None, Some(&vega))
        .await;
    assert!(st.is_success(), "{b}");
    // past the 30-day hold, another account takes the name
    s.clock.advance(31 * 24 * 3600);
    // (signing in again, in case the old session ran out over the 31 days)
    let (st, b, _, cookie) = s
        .send(
            Method::POST,
            "/api/sessions",
            Some(json!({"login": "Altair", "password": PW})),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    let vega = cookie.expect("session");
    let (thief, thief_id) = s.member("Vega", "thief@example.org").await;
    assert_ne!(thief_id, vega_id);
    // the account the name resolved to stays the admin; the new holder is not one
    assert_eq!(s.page(Some(&vega)).await.0, StatusCode::OK);
    assert_eq!(s.is_admin(&vega).await, true);
    let (status, body, _) = s.page(Some(&thief)).await;
    assert_eq!((status, body), s.missing(Some(&thief)).await);
    assert_eq!(s.is_admin(&thief).await, false);
}

/// Log lines written while `f` runs, at debug and up.
#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().expect("log").extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn a_page_name_cannot_forge_a_log_line_and_signed_out_tries_log_at_debug() {
    let s = Site::new();
    let (nova, _) = s.member("Nova", "nova@example.org").await;
    let log = Captured::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let path =
        "/api/admin/pages/x%0A2030-01-01T00:00:00Z%20INFO%20admin:%20admin%20page%20served=true";
    {
        let _g = tracing::subscriber::set_default(subscriber);
        s.send(Method::GET, path, None, Some(&nova)).await;
        s.send(Method::GET, path, None, None).await;
    }
    let text = String::from_utf8(log.0.lock().expect("log").clone()).expect("utf-8");
    let lines: Vec<&str> = text.lines().filter(|l| l.contains("admin")).collect();
    assert_eq!(lines.len(), 2, "one line per request, none forged:\n{text}");
    for l in &lines {
        assert!(l.contains(r"x\n2030"), "the newline is escaped: {l}");
    }
    assert!(
        lines[0].contains(" INFO ") && lines[0].contains("not an admin"),
        "{}",
        lines[0]
    );
    assert!(
        lines[1].contains(" DEBUG ") && lines[1].contains("not signed in"),
        "{}",
        lines[1]
    );
}
