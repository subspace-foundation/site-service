//! The admin tests' site: an app with an admin file and one page, and helpers to send requests
//! and make accounts. Shared by `admin.rs` and `admin_log.rs`.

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

pub const ORIGIN: &str = "https://example.org";
pub const PW: &str = "correct horse";
pub const COOKIE: &str = "__Host-fsid";
pub const GUIDE: &str = "<h1>Running the site</h1>\n<p>Invented guide text.</p>\n";

static NEXT: AtomicU64 = AtomicU64::new(0);

/// A folder for one test's admin file and pages, removed afterwards.
pub struct Dir(pub PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub struct Site {
    pub app: Router,
    pub state: AppState,
    pub clock: Arc<ManualClock>,
    pub mail: Arc<MemoryMailer>,
    pub admins: Arc<Admins>,
    pub dir: Dir,
}

impl Site {
    /// A site whose admin file is empty (no account exists yet to name), with the page
    /// `running-the-site`. Tests make accounts, then [`Site::set`] the file.
    pub fn new() -> Self {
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

    pub fn set_admins(&self, text: &str) {
        std::fs::write(self.dir.0.join("admins"), text).expect("admins");
    }

    pub fn reload(&self) -> Result<usize, String> {
        self.admins.reload(self.state.accounts())
    }

    /// Writes the admin file and reloads it, which must succeed.
    pub fn set(&self, text: &str) {
        self.set_admins(text);
        self.reload().expect("reload");
    }

    pub async fn send(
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
    pub async fn member(&self, name: &str, email: &str) -> (String, i64) {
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

    pub async fn page(&self, session: Option<&str>) -> (StatusCode, Value, axum::http::HeaderMap) {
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
    pub async fn missing(&self, session: Option<&str>) -> (StatusCode, Value) {
        let (s, b, ..) = self
            .send(Method::GET, "/api/no-such-path", None, session)
            .await;
        (s, b)
    }

    pub async fn is_admin(&self, session: &str) -> Value {
        let (s, b, ..) = self.send(Method::GET, "/api/me", None, Some(session)).await;
        assert_eq!(s, StatusCode::OK, "{b}");
        b["admin"].clone()
    }
}
