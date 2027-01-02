//! The inbox over HTTP: notes from the walls, direct messages between pilot names, and the name
//! lookup. Each account sees only its own notes and conversations, and nothing says which names
//! share an account.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use site_accounts::{Accounts, ManualClock, MemoryMailer};
use site_service::admin::Admins;
use site_service::ratelimit::{Limit, RateLimiter, Scope};
use site_service::{AppState, router};
use tower::ServiceExt;

const ORIGIN: &str = "https://example.org";
const COOKIE: &str = "__Host-fsid";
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
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }
}

/// Nova, Vega and Lyra are pilots; Lyra is the site's admin.
fn site_with(limits: impl FnOnce(RateLimiter) -> RateLimiter) -> Site {
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("site-inbox-{}-{n}", std::process::id()));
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
    let state = AppState::new(
        accounts,
        limits(RateLimiter::new(clock.clone())),
        clock.clone(),
        ORIGIN,
        false,
        true,
    )
    .with_admins(admins);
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
            b = b
                .header(header::CONTENT_LENGTH, body.len())
                .header(header::CONTENT_TYPE, "application/json");
        }
        let mut req = b.body(Body::from(body)).expect("request");
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([192, 0, 2, 9], 40000))));
        let res = self.app.clone().oneshot(req).await.expect("response");
        let status = res.status();
        let bytes = res
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes()
            .to_vec();
        Answer { status, bytes }
    }
    async fn get(&self, who: &str, path: &str) -> Answer {
        self.send(Method::GET, path, Some(who), Vec::new()).await
    }
    async fn ok(&self, who: &str, path: &str) -> Value {
        let a = self.get(who, path).await;
        assert_eq!(a.status, StatusCode::OK, "{path}: {}", a.text());
        a.json()
    }
    async fn post(&self, who: &str, path: &str, body: Value) -> Answer {
        self.send(Method::POST, path, Some(who), body.to_string().into_bytes())
            .await
    }
    /// Leaves a wall message a minute on; its id.
    async fn wall(&self, who: &str, wall: &str, body: Value) -> i64 {
        self.clock.advance(60);
        let a = self
            .post(who, &format!("/api/profiles/{wall}/wall"), body)
            .await;
        assert_eq!(a.status, StatusCode::OK, "{}", a.text());
        a.json()["post"]["id"].as_i64().expect("id")
    }
    /// Sends a direct message a few seconds on.
    async fn message(&self, who: &str, body: Value) -> Answer {
        self.clock.advance(5);
        self.post(who, "/api/me/messages", body).await
    }
    async fn add_name(&self, who: &str, name: &str) {
        let a = self
            .post(who, "/api/me/names", json!({ "name": name }))
            .await;
        assert_eq!(a.status, StatusCode::OK, "{}", a.text());
    }
}

fn keys(v: &Value) -> Vec<String> {
    let mut k: Vec<String> = v.as_object().expect("object").keys().cloned().collect();
    k.sort();
    k
}

#[tokio::test]
async fn every_route_needs_a_session() {
    let s = site();
    let routes = [
        (Method::GET, "/api/me/inbox", Vec::new()),
        (Method::GET, "/api/me/inbox/count?after=1", Vec::new()),
        (Method::POST, "/api/me/inbox/read", b"{}".to_vec()),
        (Method::GET, "/api/me/messages?with=Vega", Vec::new()),
        (
            Method::POST,
            "/api/me/messages",
            br#"{"to":"Vega","text":"hi"}"#.to_vec(),
        ),
        (Method::GET, "/api/names?q=Ve", Vec::new()),
    ];
    for (method, path, body) in routes {
        let a = s.send(method.clone(), path, None, body).await;
        assert_eq!(a.status, StatusCode::UNAUTHORIZED, "{method} {path}");
    }
}

#[tokio::test]
async fn notes_counts_pop_ups_and_reading() {
    let s = site();
    let top = s.wall(&s.vega, "Nova", json!({"text": "hi Nova"})).await;
    let first = s.ok(&s.nova, "/api/me/inbox/count").await;
    assert_eq!(
        first,
        json!({"notes": 1, "messages": 0, "latest": top, "latest_message": 0, "fresh": []})
    );
    let reply = s
        .wall(
            &s.lyra,
            "Nova",
            json!({"text": "me too @Nova", "reply_to": top}),
        )
        .await;
    let c = s
        .ok(&s.nova, &format!("/api/me/inbox/count?after={top}"))
        .await;
    assert_eq!(
        (c["notes"].clone(), c["latest"].clone()),
        (json!(2), json!(reply))
    );
    assert_eq!(
        c["fresh"],
        json!([{
            "id": reply, "kind": "mention", "to": "Nova", "actor": "Lyra", "actor_linked": true,
            "wall": "Nova", "thread": top, "text": "me too @Nova", "created_at": 1_800_000_120,
            "read": false,
        }])
    );
    let inbox = s.ok(&s.nova, "/api/me/inbox").await;
    assert_eq!(keys(&inbox), ["conversations", "counts", "notes"]);
    assert_eq!(
        inbox["counts"],
        json!({"notes": 2, "messages": 0, "latest": reply, "latest_message": 0})
    );
    assert_eq!(
        inbox["notes"]
            .as_array()
            .expect("notes")
            .iter()
            .map(|n| n["kind"].as_str().unwrap_or(""))
            .collect::<Vec<_>>(),
        ["mention", "wall"]
    );
    // Read up to the first; then all.
    let a = s
        .post(&s.nova, "/api/me/inbox/read", json!({"upto": top}))
        .await;
    assert_eq!(
        a.json(),
        json!({"notes": 1, "messages": 0, "latest": reply, "latest_message": 0})
    );
    let a = s.post(&s.nova, "/api/me/inbox/read", json!({})).await;
    assert_eq!(
        a.json(),
        json!({"notes": 0, "messages": 0, "latest": reply, "latest_message": 0})
    );
    assert_eq!(
        s.ok(&s.nova, "/api/me/inbox").await["notes"][1]["read"],
        json!(true)
    );
    // Vega's and Lyra's inboxes have none of Nova's notes.
    assert_eq!(s.ok(&s.lyra, "/api/me/inbox").await["notes"], json!([]));
    let vega = s.ok(&s.vega, "/api/me/inbox").await;
    assert_eq!(vega["notes"][0]["kind"], json!("reply"));
    assert_eq!(vega["notes"].as_array().map(Vec::len), Some(1));
}

#[tokio::test]
async fn a_conversation_over_http() {
    let s = site();
    let a = s
        .message(&s.nova, json!({"to": "vega", "text": "<b>hi</b> & bye"}))
        .await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.text());
    let sent = a.json();
    assert_eq!(sent["message"], json!("Sent to Vega."));
    let id = sent["sent"]["id"].as_i64().expect("id");
    assert_eq!(
        sent["sent"],
        json!({"id": id, "from": "Nova", "to": "Vega", "text": "<b>hi</b> & bye",
               "created_at": 1_800_000_005, "mine": true})
    );
    let inbox = s.ok(&s.vega, "/api/me/inbox").await;
    assert_eq!(inbox["counts"]["messages"], json!(1));
    // the newest message to Vega, for the header to notice; none to Nova, who sent it
    assert_eq!(inbox["counts"]["latest_message"], json!(id));
    let c = s.ok(&s.vega, "/api/me/inbox/count").await;
    assert_eq!(
        (c["messages"].clone(), c["latest_message"].clone()),
        (json!(1), json!(id))
    );
    assert_eq!(
        s.ok(&s.nova, "/api/me/inbox/count").await["latest_message"],
        json!(0)
    );
    assert_eq!(
        inbox["conversations"],
        json!([{"id": id, "with": "Nova", "as": "Vega", "linked": true,
                "last": "<b>hi</b> & bye", "at": 1_800_000_005, "from_me": false, "unread": 1}])
    );
    let t = s
        .ok(&s.vega, &format!("/api/me/messages?message={id}"))
        .await;
    assert_eq!(keys(&t), ["as", "linked", "messages", "more", "with"]);
    assert_eq!(
        (t["with"].clone(), t["as"].clone(), t["linked"].clone()),
        (json!("Nova"), json!("Vega"), json!(true))
    );
    assert_eq!(t["messages"][0]["mine"], json!(false));
    assert_eq!(
        s.ok(&s.vega, "/api/me/inbox").await["counts"]["messages"],
        json!(0)
    );
    // The answer, by name; the thread pages with before.
    s.message(&s.vega, json!({"to": "Nova", "text": "yes"}))
        .await;
    let t = s.ok(&s.nova, "/api/me/messages?with=Vega").await;
    assert_eq!(
        t["messages"]
            .as_array()
            .expect("messages")
            .iter()
            .map(|m| m["text"].as_str().unwrap_or(""))
            .collect::<Vec<_>>(),
        ["<b>hi</b> & bye", "yes"]
    );
    let last = t["messages"][1]["id"].as_i64().expect("id");
    let older = s
        .ok(
            &s.nova,
            &format!("/api/me/messages?with=Vega&before={last}"),
        )
        .await;
    assert_eq!(older["messages"].as_array().map(Vec::len), Some(1));
    // A pilot nobody has written to opens as an empty conversation.
    let empty = s.ok(&s.nova, "/api/me/messages?with=Lyra").await;
    assert_eq!(
        (empty["messages"].clone(), empty["more"].clone()),
        (json!([]), json!(false))
    );
}

#[tokio::test]
async fn nobody_else_sees_a_conversation_or_learns_other_names() {
    let s = site();
    s.add_name(&s.nova, "Star").await;
    let a = s
        .message(&s.nova, json!({"to": "Vega", "as": "Star", "text": "psst"}))
        .await;
    let id = a.json()["sent"]["id"].as_i64().expect("id");
    let a = s
        .get(&s.lyra, &format!("/api/me/messages?message={id}"))
        .await;
    assert_eq!(
        (a.status, a.code().as_str()),
        (StatusCode::NOT_FOUND, "no_such_conversation")
    );
    assert_eq!(
        s.ok(&s.lyra, "/api/me/inbox").await["conversations"],
        json!([])
    );
    // Vega sees Star, never Nova.
    let inbox = s.get(&s.vega, "/api/me/inbox").await.text();
    assert!(inbox.contains("Star") && !inbox.contains("Nova"), "{inbox}");
    let t = s
        .get(&s.vega, &format!("/api/me/messages?message={id}"))
        .await
        .text();
    assert!(!t.contains("Nova"), "{t}");
}

#[tokio::test]
async fn refusals() {
    let s = site();
    s.add_name(&s.nova, "Star").await;
    let cases = [
        (
            json!({"to": "Vega", "text": "hi"}),
            StatusCode::UNPROCESSABLE_ENTITY,
            "as_required",
        ),
        (
            json!({"to": "Vega", "as": "Lyra", "text": "hi"}),
            StatusCode::NOT_FOUND,
            "not_your_name",
        ),
        (
            json!({"to": "Star", "as": "Nova", "text": "hi"}),
            StatusCode::UNPROCESSABLE_ENTITY,
            "own_name",
        ),
        (
            json!({"to": "Nobody", "as": "Nova", "text": "hi"}),
            StatusCode::NOT_FOUND,
            "no_such_pilot",
        ),
        (
            json!({"to": "x".repeat(65), "as": "Nova", "text": "hi"}),
            StatusCode::NOT_FOUND,
            "no_such_pilot",
        ),
        (
            json!({"to": "Vega", "as": "Nova", "text": "  "}),
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_message",
        ),
        (
            json!({"to": "Vega", "as": "Nova", "text": "x".repeat(1001)}),
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_message",
        ),
        (
            json!({"to": "Vega", "as": "Nova", "text": "hi", "cc": "Lyra"}),
            StatusCode::BAD_REQUEST,
            "bad_request",
        ),
    ];
    for (body, status, code) in cases {
        let a = s.message(&s.nova, body.clone()).await;
        assert_eq!(
            (a.status, a.code().as_str()),
            (status, code),
            "{body}: {}",
            a.text()
        );
    }
    // Sending is slowed: a second message at once is refused.
    let ok = s
        .message(&s.nova, json!({"to": "Vega", "as": "Nova", "text": "one"}))
        .await;
    assert_eq!(ok.status, StatusCode::OK);
    let a = s
        .post(
            &s.nova,
            "/api/me/messages",
            json!({"to": "Lyra", "as": "Nova", "text": "two"}),
        )
        .await;
    assert_eq!(
        (a.status, a.code().as_str()),
        (StatusCode::TOO_MANY_REQUESTS, "message_limit")
    );
    // A hidden profile takes none.
    let hide = s
        .post(&s.lyra, "/api/admin/profiles/Vega", json!({"hidden": true}))
        .await;
    assert_eq!(hide.status, StatusCode::OK, "{}", hide.text());
    let a = s
        .message(&s.nova, json!({"to": "Vega", "as": "Nova", "text": "hi"}))
        .await;
    assert_eq!(a.code(), "no_such_pilot");
    // Nor sends any.
    let hide = s
        .post(&s.lyra, "/api/admin/profiles/Star", json!({"hidden": true}))
        .await;
    assert_eq!(hide.status, StatusCode::OK, "{}", hide.text());
    let a = s
        .message(&s.nova, json!({"to": "Lyra", "as": "Star", "text": "hi"}))
        .await;
    assert_eq!(
        (a.status, a.code().as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, "invalid_message")
    );
    assert!(!a.text().contains("Nova"), "{}", a.text());
    // Conversation queries.
    for q in [
        "",
        "?with=Vega&message=1",
        "?message=1&as=Nova",
        "?with=Vega&to=Lyra",
        "?message=x",
    ] {
        let a = s.get(&s.nova, &format!("/api/me/messages{q}")).await;
        assert_eq!(a.status, StatusCode::BAD_REQUEST, "{q}");
    }
    let a = s.get(&s.nova, "/api/me/messages?with=Vega").await;
    assert_eq!(a.code(), "as_required");
    let a = s.get(&s.nova, "/api/me/inbox/count?after=x").await;
    assert_eq!(a.status, StatusCode::BAD_REQUEST);
    let a = s
        .post(&s.nova, "/api/me/inbox/read", json!({"upto": "x"}))
        .await;
    assert_eq!(a.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn name_lookup() {
    let s = site();
    s.add_name(&s.nova, "Novice").await;
    assert_eq!(s.ok(&s.vega, "/api/names?q=N").await, json!({"names": []}));
    assert_eq!(s.ok(&s.vega, "/api/names").await, json!({"names": []}));
    assert_eq!(
        s.ok(&s.vega, "/api/names?q=nOV").await,
        json!({"names": ["Nova", "Novice"]})
    );
    assert_eq!(
        s.ok(&s.vega, "/api/names?q=ova").await,
        json!({"names": []})
    );
    let hide = s
        .post(
            &s.lyra,
            "/api/admin/profiles/Novice",
            json!({"hidden": true}),
        )
        .await;
    assert_eq!(hide.status, StatusCode::OK, "{}", hide.text());
    assert_eq!(
        s.ok(&s.vega, "/api/names?q=nov").await,
        json!({"names": ["Nova"]})
    );
    let a = s.get(&s.vega, "/api/names?q=no&x=1").await;
    assert_eq!(a.status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn name_lookups_are_rate_limited_per_account() {
    let s = site_with(|rl| {
        rl.with_limit(
            Scope::NameLookups,
            Limit {
                burst: 1,
                per_secs: 3600,
            },
        )
    });
    assert_eq!(
        s.get(&s.vega, "/api/names?q=no").await.status,
        StatusCode::OK
    );
    let a = s.get(&s.vega, "/api/names?q=no").await;
    assert_eq!(
        (a.status, a.code().as_str()),
        (StatusCode::TOO_MANY_REQUESTS, "rate_limited")
    );
    assert_eq!(
        s.get(&s.nova, "/api/names?q=ve").await.status,
        StatusCode::OK
    );
}

#[tokio::test]
async fn inbox_reads_are_rate_limited_per_account() {
    let s = site_with(|rl| {
        rl.with_limit(
            Scope::InboxReads,
            Limit {
                burst: 2,
                per_secs: 3600,
            },
        )
    });
    // a malformed query or body is refused first and costs nothing
    assert_eq!(
        s.get(&s.vega, "/api/me/inbox/count?after=x").await.status,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        s.post(&s.vega, "/api/me/inbox/read", json!({"upto": "x"}))
            .await
            .status,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(s.get(&s.vega, "/api/me/inbox").await.status, StatusCode::OK);
    assert_eq!(
        s.get(&s.vega, "/api/me/inbox/count").await.status,
        StatusCode::OK
    );
    for path in ["/api/me/inbox", "/api/me/inbox/count?after=0"] {
        let a = s.get(&s.vega, path).await;
        assert_eq!(
            (a.status, a.code().as_str()),
            (StatusCode::TOO_MANY_REQUESTS, "rate_limited"),
            "{path}"
        );
    }
    assert_eq!(
        s.get(&s.nova, "/api/me/inbox/count").await.status,
        StatusCode::OK
    );
    // marking read counts toward the same limit
    let a = s.post(&s.vega, "/api/me/inbox/read", json!({})).await;
    assert_eq!(
        (a.status, a.code().as_str()),
        (StatusCode::TOO_MANY_REQUESTS, "rate_limited")
    );
    let b = s.post(&s.lyra, "/api/me/inbox/read", json!({})).await;
    assert_eq!(b.status, StatusCode::OK, "another account's own");
}
