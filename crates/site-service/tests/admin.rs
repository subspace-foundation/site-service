//! The admin role, set in the admin file only, and the admin pages: a signed-in admin gets a
//! page; anyone else (signed out, a normal account, an admin since removed) gets the same 404 as
//! a path that does not exist.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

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
    mail: Arc<MemoryMailer>,
    admins: Arc<Admins>,
    dir: Dir,
}

impl Site {
    /// A site whose admin file says `admins`, with the page `running-the-site`.
    fn new(admins: &str) -> Self {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("site-admin-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("pages")).expect("dir");
        std::fs::write(dir.join("admins"), admins).expect("admins");
        std::fs::write(dir.join("pages/running-the-site.html"), GUIDE).expect("page");
        let clock = Arc::new(ManualClock::at(1_800_000_000));
        let mail = Arc::new(MemoryMailer::new());
        let accounts = Accounts::in_memory(ORIGIN, clock.clone(), mail.clone()).expect("accounts");
        let admins = Arc::new(Admins::load(&dir.join("admins")).expect("admin file"));
        let state = AppState::new(
            accounts,
            RateLimiter::new(clock.clone()),
            clock,
            ORIGIN,
            true,
            true,
        )
        .with_admins(admins.clone())
        .with_admin_pages(dir.join("pages"));
        Self {
            app: router(state),
            mail,
            admins,
            dir: Dir(dir),
        }
    }

    fn set_admins(&self, text: &str) {
        std::fs::write(self.dir.0.join("admins"), text).expect("admins");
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
    let s = Site::new("# the site's admins\nVega\n");
    let (admin, _) = s.member("Vega", "vega@example.org").await;
    let (normal, _) = s.member("Nova", "nova@example.org").await;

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
    let s = Site::new("");
    let (by_id, id) = s.member("Orion", "orion@example.org").await;
    let (by_name, _) = s.member("Lyra Star", "lyra@example.org").await;
    s.set_admins(&format!("{id}\nlyra star\n"));
    s.admins.reload().expect("reload");
    assert_eq!(s.page(Some(&by_id)).await.0, StatusCode::OK);
    assert_eq!(s.page(Some(&by_name)).await.0, StatusCode::OK);
}

#[tokio::test]
async fn a_reload_picks_up_admins_added_and_removed() {
    let s = Site::new("Vega\n");
    let (vega, _) = s.member("Vega", "vega@example.org").await;
    let (nova, _) = s.member("Nova", "nova@example.org").await;
    assert_eq!(s.page(Some(&nova)).await.0, StatusCode::NOT_FOUND);
    // until the reload, the file's new text changes nothing
    s.set_admins("Nova\n");
    assert_eq!(s.page(Some(&vega)).await.0, StatusCode::OK);
    assert_eq!(s.admins.reload(), Ok(1));
    assert_eq!(s.page(Some(&nova)).await.0, StatusCode::OK);
    // the removed admin, still signed in, gets the plain 404
    let (status, body, _) = s.page(Some(&vega)).await;
    assert_eq!((status, body), s.missing(Some(&vega)).await);
    assert_eq!(s.is_admin(&vega).await, false);
    assert_eq!(s.is_admin(&nova).await, true);
}

#[tokio::test]
async fn a_bad_admin_file_is_refused_and_a_reload_keeps_the_last_good_list() {
    let s = Site::new("Vega\n");
    let (vega, _) = s.member("Vega", "vega@example.org").await;
    s.set_admins("Vega\nnot/a name\n");
    let e = s.admins.reload().expect_err("refused");
    assert!(e.contains("line 2"), "{e}");
    assert_eq!(s.page(Some(&vega)).await.0, StatusCode::OK, "unchanged");
    std::fs::remove_file(s.dir.0.join("admins")).expect("rm");
    assert!(s.admins.reload().is_err());
    assert_eq!(s.page(Some(&vega)).await.0, StatusCode::OK, "unchanged");
    // and at start a bad file stops the service
    let bad = s.dir.0.join("bad");
    std::fs::write(&bad, "\u{1}\n").expect("bad");
    assert!(Admins::load(&bad).is_err());
}

#[tokio::test]
async fn an_admin_gets_404_for_a_page_that_is_not_there() {
    let s = Site::new("Vega\n");
    let (vega, _) = s.member("Vega", "vega@example.org").await;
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
    let app = router(AppState::new(
        accounts,
        RateLimiter::new(clock.clone()),
        clock,
        ORIGIN,
        true,
        true,
    ));
    let s = Site {
        app,
        mail,
        admins: Arc::new(Admins::none()),
        dir: Dir(std::env::temp_dir().join("site-admin-none-unused")),
    };
    let (session, _) = s.member("Vega", "vega@example.org").await;
    assert_eq!(s.is_admin(&session).await, false);
    assert_eq!(s.page(Some(&session)).await.0, StatusCode::NOT_FOUND);
}
