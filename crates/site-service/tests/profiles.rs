//! Pilot profiles and walls over HTTP: anyone reads them; the holder of a name saves its profile
//! with one of its own ship graphics as avatar; signed-in pilots leave and remove wall messages;
//! the site's admins moderate, and everyone else asking for that gets the plain 404.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use site_accounts::{Accounts, ManualClock, MemoryMailer};
use site_service::admin::Admins;
use site_service::ratelimit::{Limit, RateLimiter, Scope};
use site_service::uploads::{self, Uploads};
use site_service::{AppState, router};
use tower::ServiceExt;

const ORIGIN: &str = "https://example.org";
const COOKIE: &str = "__Host-fsid";
const BASE: &str = "https://files.example.org/u";
static NEXT: AtomicU32 = AtomicU32::new(0);

struct Site {
    dir: PathBuf,
    app: Router,
    clock: Arc<ManualClock>,
    nova: String,
    vega: String,
    lyra: String,
}

impl Drop for Site {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    bytes: Vec<u8>,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_slice(&self.bytes).unwrap_or(Value::Null)
    }
    fn code(&self) -> String {
        self.json()["error"]["code"]
            .as_str()
            .unwrap_or("")
            .to_owned()
    }
}

/// Nova and Vega are pilots; Lyra is the site's admin.
fn site_with(limits: impl FnOnce(RateLimiter) -> RateLimiter) -> Site {
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("site-profiles-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    let clock = Arc::new(ManualClock::at(1_800_000_000));
    let accounts = Accounts::open(
        &dir.join("site.db"),
        ORIGIN,
        clock.clone(),
        Arc::new(MemoryMailer::new()),
    )
    .expect("open");
    let token = |n: &str| {
        accounts
            .sign_up_without_email(n, "correct horse")
            .expect("sign up")
            .token
    };
    let (nova, vega, lyra) = (token("Nova"), token("Vega"), token("Lyra"));
    std::fs::write(dir.join("admins"), "Lyra\n").expect("admins");
    let admins = Arc::new(Admins::load(&dir.join("admins"), &accounts).expect("admin file"));
    let up =
        Uploads::new(dir.join("uploads"), &format!("{BASE}/"), uploads::SITE_MAX).expect("uploads");
    let state = AppState::new(
        accounts,
        limits(RateLimiter::new(clock.clone())),
        clock.clone(),
        ORIGIN,
        false,
        true,
    )
    .with_admins(admins)
    .with_uploads(Arc::new(up));
    Site {
        dir,
        app: router(state),
        clock,
        nova,
        vega,
        lyra,
    }
}

fn site() -> Site {
    site_with(|rl| rl)
}

impl Site {
    async fn send(&self, method: Method, path: &str, who: Option<&str>, body: Vec<u8>) -> Answer {
        let mut b = Request::builder()
            .method(method)
            .uri(path)
            .header(header::ORIGIN, ORIGIN);
        if let Some(s) = who {
            b = b.header(header::COOKIE, format!("{COOKIE}={s}"));
        }
        if !body.is_empty() {
            b = b.header(header::CONTENT_LENGTH, body.len());
        }
        if body.first() == Some(&b'{') {
            b = b.header(header::CONTENT_TYPE, "application/json");
        }
        let mut req = b.body(Body::from(body)).expect("request");
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([192, 0, 2, 9], 40000))));
        let res = self.app.clone().oneshot(req).await.expect("response");
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = res
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes()
            .to_vec();
        Answer {
            status,
            headers,
            bytes,
        }
    }
    async fn get(&self, path: &str, who: Option<&str>) -> Answer {
        self.send(Method::GET, path, who, Vec::new()).await
    }
    async fn post(&self, path: &str, who: Option<&str>, body: Value) -> Answer {
        self.send(Method::POST, path, who, body.to_string().into_bytes())
            .await
    }
    /// Keeps a ship graphic for `who`, made by its pilot `by`, and returns its Armory id.
    async fn ship(&self, who: &str, by: &str, sheet: &str) -> String {
        let a = self
            .send(
                Method::POST,
                &format!("/api/me/armory/files?kind=graphic&sheet={sheet}&name=Mine&made_by={by}"),
                Some(who),
                bmp(360, 144),
            )
            .await;
        assert_eq!(a.status, StatusCode::CREATED, "{:?}", a.json());
        a.json()["id"].as_str().expect("id").to_owned()
    }
}

/// An 8-bit BMP of `w`×`h`.
fn bmp(w: u32, h: u32) -> Vec<u8> {
    let row = (w * 8).div_ceil(32) * 4;
    let offset = 14 + 40 + 1024;
    let len = offset + (row * h) as usize;
    let mut b = Vec::with_capacity(len);
    b.extend_from_slice(b"BM");
    b.extend_from_slice(&(len as u32).to_le_bytes());
    b.extend_from_slice(&[0; 4]);
    b.extend_from_slice(&(offset as u32).to_le_bytes());
    b.extend_from_slice(&40u32.to_le_bytes());
    b.extend_from_slice(&w.to_le_bytes());
    b.extend_from_slice(&h.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&8u16.to_le_bytes());
    b.resize(offset, 0);
    b.resize(len, 7);
    b
}

#[tokio::test]
async fn anyone_reads_a_profile_and_it_carries_nothing_private() {
    let s = site();
    let a = s.get("/api/profiles/nova", None).await;
    assert_eq!(a.status, StatusCode::OK);
    let p = a.json();
    assert_eq!(p["name"], "Nova");
    assert_eq!(p["mine"], false);
    assert_eq!(p["show"], json!({"contribs": true, "arenas": true}));
    assert!(p.get("choices").is_none(), "only for its owner");
    let text = String::from_utf8_lossy(&a.bytes).to_string();
    for private in ["@", "email", "account", "Vega", "Lyra"] {
        assert!(!text.contains(private), "{private} in {text}");
    }
    let own = s.get("/api/profiles/Nova", Some(&s.nova)).await.json();
    assert_eq!(own["mine"], true);
    assert_eq!(own["choices"], json!([]));
    let a = s.get("/api/profiles/Nobody", None).await;
    assert_eq!(
        (a.status, a.code().as_str()),
        (StatusCode::NOT_FOUND, "no_such_pilot")
    );
    let long = "x".repeat(65);
    assert_eq!(
        s.get(&format!("/api/profiles/{long}"), None).await.status,
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn the_holder_saves_its_profile_and_shows_its_own_ship() {
    let s = site();
    let ship = s.ship(&s.nova, "Nova", "ship2").await;
    let body =
        json!({"name": "Nova", "bio": "Flies fast.", "avatar": ship, "show_contribs": false});
    let a = s.post("/api/me/profile", None, body.clone()).await;
    assert_eq!(a.status, StatusCode::UNAUTHORIZED);
    let a = s.post("/api/me/profile", Some(&s.vega), body.clone()).await;
    assert_eq!(
        (a.status, a.code().as_str()),
        (StatusCode::NOT_FOUND, "not_your_name")
    );
    let vega_ship = s.ship(&s.vega, "Vega", "ship1").await;
    let a = s
        .post(
            "/api/me/profile",
            Some(&s.nova),
            json!({"name": "Nova", "avatar": vega_ship}),
        )
        .await;
    assert_eq!(
        (a.status, a.code().as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, "invalid_profile")
    );
    let a = s.post("/api/me/profile", Some(&s.nova), body).await;
    assert_eq!(a.status, StatusCode::OK, "{:?}", a.json());
    let p = a.json();
    assert_eq!(
        (p["bio"].as_str(), p["avatar"].as_bool()),
        (Some("Flies fast."), Some(true))
    );
    assert_eq!(p["avatar_id"], ship.as_str(), "its owner knows which item");
    // Anyone else learns only that there is one: the item's id would link profiles of one
    // account.
    for who in [None, Some(s.vega.as_str())] {
        let a = s.get("/api/profiles/nova", who).await;
        assert_eq!(a.json()["avatar"], true);
        assert!(a.json().get("avatar_id").is_none());
        assert!(
            !String::from_utf8_lossy(&a.bytes).contains(&ship),
            "{:?}",
            a.json()
        );
    }
    assert_eq!(p["show"], json!({"contribs": false, "arenas": true}));
    assert_eq!(p["choices"][0]["sheet"], "ship2");
    let img = s.get("/api/profiles/nova/avatar", None).await;
    assert_eq!(img.status, StatusCode::OK);
    assert_eq!(img.bytes, bmp(360, 144));
    assert_eq!(
        img.headers[header::CONTENT_TYPE],
        "application/octet-stream"
    );
    assert_eq!(
        img.headers[header::CONTENT_DISPOSITION],
        "attachment; filename=\"avatar.bmp\"",
        "not the Armory's file name"
    );
    assert_eq!(img.headers[header::CACHE_CONTROL], "private, no-cache");
    assert_eq!(
        s.get("/api/profiles/vega/avatar", None).await.status,
        StatusCode::NOT_FOUND
    );
    let a = s
        .post(
            "/api/me/profile",
            Some(&s.nova),
            json!({"name": "Nova", "bio": "x".repeat(281)}),
        )
        .await;
    assert_eq!(a.status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn pilots_leave_reply_and_remove_wall_messages() {
    let s = site();
    let a = s
        .post("/api/profiles/nova/wall", None, json!({"text": "Hi."}))
        .await;
    assert_eq!(a.status, StatusCode::UNAUTHORIZED);
    let a = s
        .post(
            "/api/profiles/nova/wall",
            Some(&s.vega),
            json!({"text": "Hi @Nova."}),
        )
        .await;
    assert_eq!(a.status, StatusCode::OK, "{:?}", a.json());
    assert_eq!(a.json()["message"], "Posted.");
    let top = a.json()["post"]["id"].as_i64().expect("id");
    assert_eq!(a.json()["post"]["mentions"], json!(["Nova"]));
    let a = s
        .post(
            "/api/profiles/nova/wall",
            Some(&s.vega),
            json!({"text": "Again."}),
        )
        .await;
    assert_eq!(
        (a.status, a.code().as_str()),
        (StatusCode::TOO_MANY_REQUESTS, "wall_limit")
    );
    s.clock.advance(16);
    let a = s
        .post(
            "/api/profiles/nova/wall",
            Some(&s.nova),
            json!({"text": "Thanks.", "reply_to": top}),
        )
        .await;
    assert_eq!(a.json()["post"]["parent_id"], top);
    let reply = a.json()["post"]["id"].as_i64().expect("id");

    let w = s.get("/api/profiles/nova/wall", None).await;
    assert_eq!(w.status, StatusCode::OK);
    let w = w.json();
    assert_eq!(
        (w["more"].as_bool(), w["can_post"].as_bool()),
        (Some(false), Some(false))
    );
    assert_eq!(w["posts"][0]["author"], "Vega");
    assert_eq!(w["posts"][0]["author_linked"], true);
    assert_eq!(w["posts"][0]["replies"][0]["text"], "Thanks.");
    assert_eq!(w["posts"][0]["can_remove"], false);
    let w = s.get("/api/profiles/nova/wall", Some(&s.vega)).await.json();
    assert_eq!(
        (
            w["posts"][0]["can_remove"].as_bool(),
            w["posts"][0]["replies"][0]["can_remove"].as_bool()
        ),
        (Some(true), Some(false))
    );
    assert_eq!(
        s.get("/api/profiles/nova/wall?before=x", None).await.status,
        StatusCode::BAD_REQUEST
    );

    let del = |who: &str, id: i64| {
        let who = who.to_owned();
        let s = &s;
        async move {
            s.send(
                Method::DELETE,
                &format!("/api/profiles/nova/wall/{id}"),
                Some(&who),
                Vec::new(),
            )
            .await
        }
    };
    let a = del(&s.vega, reply).await;
    assert_eq!(
        (a.status, a.code().as_str()),
        (StatusCode::FORBIDDEN, "not_yours")
    );
    assert_eq!(
        del(&s.nova, reply).await.status,
        StatusCode::NO_CONTENT,
        "the wall's owner"
    );
    assert_eq!(
        del(&s.lyra, top).await.status,
        StatusCode::NO_CONTENT,
        "staff"
    );
    let a = del(&s.nova, top).await;
    assert_eq!(
        (a.status, a.code().as_str()),
        (StatusCode::NOT_FOUND, "no_such_post")
    );
    assert_eq!(
        s.send(
            Method::DELETE,
            "/api/profiles/nova/wall/abc",
            Some(&s.nova),
            Vec::new()
        )
        .await
        .status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        s.get("/api/profiles/nova/wall", None).await.json()["posts"],
        json!([])
    );
}

#[tokio::test]
async fn only_admins_moderate_and_a_hidden_profile_reads_as_missing() {
    let s = site();
    let ship = s.ship(&s.nova, "Nova", "ship4").await;
    let a = s
        .post(
            "/api/me/profile",
            Some(&s.nova),
            json!({"name": "Nova", "bio": "Rude.", "avatar": ship}),
        )
        .await;
    assert_eq!(a.status, StatusCode::OK);
    assert_eq!(
        s.get("/api/profiles/nova/avatar", None).await.status,
        StatusCode::OK
    );
    let body = json!({"clear_bio": true, "hidden": true});
    for who in [None, Some(s.nova.as_str()), Some(s.vega.as_str())] {
        let a = s.post("/api/admin/profiles/nova", who, body.clone()).await;
        assert_eq!(a.status, StatusCode::NOT_FOUND, "the plain 404");
        assert_eq!(a.code(), "not_found");
    }
    let a = s
        .post("/api/admin/profiles/nova", Some(&s.lyra), body)
        .await;
    assert_eq!(a.status, StatusCode::OK, "{:?}", a.json());
    assert_eq!(
        (a.json()["hidden"].as_bool(), a.json()["bio"].as_str()),
        (Some(true), Some(""))
    );
    assert_eq!(
        s.get("/api/profiles/nova", None).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        s.get("/api/profiles/nova", Some(&s.vega)).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        s.get("/api/profiles/nova/wall", None).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        s.get("/api/profiles/nova/avatar", None).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        s.get("/api/profiles/nova/avatar", Some(&s.vega))
            .await
            .status,
        StatusCode::NOT_FOUND
    );
    for who in [&s.nova, &s.lyra] {
        assert_eq!(
            s.get("/api/profiles/nova/avatar", Some(who)).await.status,
            StatusCode::OK,
            "the owner and staff see it, as they see the profile"
        );
    }
    assert_eq!(
        s.get("/api/profiles/nova", Some(&s.nova)).await.json()["hidden"],
        true
    );
    assert_eq!(
        s.get("/api/profiles/nova", Some(&s.lyra)).await.json()["staff"],
        true
    );
    let a = s
        .post(
            "/api/admin/profiles/nova",
            Some(&s.lyra),
            json!({"hidden": "yes"}),
        )
        .await;
    assert_eq!(a.status, StatusCode::BAD_REQUEST);
    let a = s
        .post(
            "/api/admin/profiles/nobody",
            Some(&s.lyra),
            json!({"hidden": false}),
        )
        .await;
    assert_eq!(a.status, StatusCode::NOT_FOUND);
    s.post(
        "/api/admin/profiles/nova",
        Some(&s.lyra),
        json!({"hidden": false}),
    )
    .await;
    assert_eq!(
        s.get("/api/profiles/nova", None).await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn reads_and_saves_are_limited() {
    let s = site_with(|rl| {
        rl.with_limit(
            Scope::PublicProfiles,
            Limit {
                burst: 2,
                per_secs: 60,
            },
        )
        .with_limit(
            Scope::ProfileWrites,
            Limit {
                burst: 1,
                per_secs: 3600,
            },
        )
        .with_limit(
            Scope::WallRemovals,
            Limit {
                burst: 1,
                per_secs: 3600,
            },
        )
        .with_limit(
            Scope::ProfileModeration,
            Limit {
                burst: 1,
                per_secs: 3600,
            },
        )
    });
    assert_eq!(
        s.get("/api/profiles/nova", None).await.status,
        StatusCode::OK
    );
    assert_eq!(
        s.get("/api/profiles/nova/wall", None).await.status,
        StatusCode::OK
    );
    let a = s.get("/api/profiles/nova/avatar", None).await;
    assert_eq!(
        (a.status, a.code().as_str()),
        (StatusCode::TOO_MANY_REQUESTS, "rate_limited")
    );
    let save = json!({"name": "Nova", "bio": "One."});
    assert_eq!(
        s.post("/api/me/profile", Some(&s.nova), save.clone())
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(
        s.post("/api/me/profile", Some(&s.nova), save).await.status,
        StatusCode::TOO_MANY_REQUESTS
    );
    let del = |id: &str| format!("/api/profiles/nova/wall/{id}");
    assert_eq!(
        s.send(Method::DELETE, &del("1"), Some(&s.nova), Vec::new())
            .await
            .status,
        StatusCode::NOT_FOUND,
        "counted though there was no such message"
    );
    let a = s
        .send(Method::DELETE, &del("2"), Some(&s.nova), Vec::new())
        .await;
    assert_eq!(
        (a.status, a.code().as_str()),
        (StatusCode::TOO_MANY_REQUESTS, "rate_limited")
    );
    let hide = json!({"hidden": true});
    assert_eq!(
        s.post("/api/admin/profiles/vega", Some(&s.lyra), hide.clone())
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(
        s.post("/api/admin/profiles/vega", Some(&s.lyra), hide.clone())
            .await
            .status,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        s.post("/api/admin/profiles/vega", Some(&s.nova), hide)
            .await
            .status,
        StatusCode::NOT_FOUND,
        "still the plain 404 to anyone else"
    );
}
