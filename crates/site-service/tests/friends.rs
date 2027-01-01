//! Friends over HTTP: a signed-in account asks a pilot name to be friends as one of its own names,
//! accepts, ends friendships and turns requests down; each side sees only the two names joined, and
//! nobody else sees anything. Where a friend is online is "offline or unknown" until zones share it.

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
    nova: String,
    vega: String,
    lyra: String,
    /// The sessions of `Pilot000` and on.
    pilots: Vec<String>,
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

/// Nova, Vega and Lyra are pilots (Lyra the site's admin), and `extra` more are named `Pilot000`
/// and on.
fn site_with(extra: usize, limits: impl FnOnce(RateLimiter) -> RateLimiter) -> Site {
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("site-friends-{}-{n}", std::process::id()));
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
    let pilots = (0..extra).map(|i| token(&format!("Pilot{i:03}"))).collect();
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
        nova,
        vega,
        lyra,
        pilots,
    }
}

fn site() -> Site {
    site_with(0, |rl| rl)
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
    async fn list(&self, who: &str) -> Value {
        let a = self
            .send(Method::GET, "/api/me/friends", Some(who), Vec::new())
            .await;
        assert_eq!(a.status, StatusCode::OK, "{}", a.text());
        a.json()
    }
    async fn add(&self, who: &str, body: Value) -> Answer {
        self.send(
            Method::POST,
            "/api/me/friends",
            Some(who),
            body.to_string().into_bytes(),
        )
        .await
    }
    async fn remove(&self, who: &str, path: &str) -> Answer {
        self.send(
            Method::DELETE,
            &format!("/api/me/friends/{path}"),
            Some(who),
            Vec::new(),
        )
        .await
    }
    async fn add_name(&self, who: &str, name: &str) {
        let a = self
            .send(
                Method::POST,
                "/api/me/names",
                Some(who),
                json!({ "name": name }).to_string().into_bytes(),
            )
            .await;
        assert_eq!(a.status, StatusCode::OK, "{}", a.text());
    }
}

fn names(list: &Value, part: &str) -> Vec<(String, String)> {
    list[part]
        .as_array()
        .expect("array")
        .iter()
        .map(|x| {
            (
                x["name"].as_str().unwrap_or("").to_owned(),
                x["as"].as_str().unwrap_or("").to_owned(),
            )
        })
        .collect()
}

fn pair(a: &str, b: &str) -> (String, String) {
    (a.to_owned(), b.to_owned())
}

#[tokio::test]
async fn every_route_needs_a_session() {
    let s = site();
    let routes = [
        (Method::GET, "/api/me/friends", Vec::new()),
        (
            Method::POST,
            "/api/me/friends",
            br#"{"name":"Vega"}"#.to_vec(),
        ),
        (Method::DELETE, "/api/me/friends/Vega", Vec::new()),
    ];
    for (method, path, body) in routes {
        let a = s.send(method.clone(), path, None, body).await;
        assert_eq!(a.status, StatusCode::UNAUTHORIZED, "{method} {path}");
    }
}

#[tokio::test]
async fn asking_and_accepting_over_http() {
    let s = site();
    let a = s.add(&s.nova, json!({"name": "vega"})).await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.text());
    let j = a.json();
    assert_eq!(j["state"], "asked");
    assert_eq!(j["message"], "Asked Vega to be friends.");
    assert_eq!(
        (j["name"].clone(), j["as"].clone()),
        (json!("Vega"), json!("Nova"))
    );
    assert_eq!(names(&j["list"], "outgoing"), [pair("Vega", "Nova")]);
    let again = s.add(&s.nova, json!({"name": "Vega"})).await.json();
    assert_eq!(again["state"], "asked");
    assert_eq!(
        again["message"],
        "You have already asked Vega; no answer yet."
    );

    let vega = s.list(&s.vega).await;
    assert_eq!(
        vega["incoming"],
        json!([{"name": "Nova", "as": "Vega", "since": 1_800_000_000}])
    );
    assert_eq!(vega["max"], json!({"friends": 200, "waiting": 25}));

    let yes = s.add(&s.vega, json!({"name": "Nova"})).await.json();
    assert_eq!(yes["state"], "friends");
    assert_eq!(yes["message"], "You and Nova are now friends.");
    for (who, other, me) in [(&s.nova, "Nova", "Vega"), (&s.vega, "Vega", "Nova")] {
        let l = s.list(who).await;
        assert_eq!(
            l["friends"],
            json!([{"name": me, "as": other, "since": 1_800_000_000,
                    "online": null, "zone": null, "arena": null}]),
        );
        assert_eq!(
            (l["incoming"].clone(), l["outgoing"].clone()),
            (json!([]), json!([]))
        );
    }
    let known = s.add(&s.nova, json!({"name": "Vega"})).await.json();
    assert_eq!(known["message"], "You and Vega are already friends.");
}

#[tokio::test]
async fn nothing_reaches_anyone_else_and_other_names_stay_unlinked() {
    let s = site();
    s.add_name(&s.nova, "Star").await;
    let asked = s.add(&s.nova, json!({"name": "Vega", "as": "Star"})).await;
    let accepted = s.add(&s.vega, json!({"name": "Star"})).await;
    s.add(&s.nova, json!({"name": "Lyra", "as": "Star"})).await;
    s.add(&s.nova, json!({"name": "Vega", "as": "Nova"})).await;
    let declined = s.remove(&s.vega, "Nova").await;
    assert_eq!(declined.status, StatusCode::OK, "{}", declined.text());
    // What Vega is told, asking or turning down, names only the names Vega dealt with.
    for a in [&accepted, &declined] {
        let list = a.json()["list"].to_string();
        assert!(!list.contains("Nova"), "{list}");
    }
    assert_eq!(
        names(&asked.json()["list"], "outgoing"),
        [pair("Vega", "Star")]
    );

    let vega = s
        .send(Method::GET, "/api/me/friends", Some(&s.vega), Vec::new())
        .await;
    assert_eq!(names(&vega.json(), "friends"), [pair("Star", "Vega")]);
    let lyra = s
        .send(Method::GET, "/api/me/friends", Some(&s.lyra), Vec::new())
        .await;
    assert_eq!(names(&lyra.json(), "incoming"), [pair("Star", "Lyra")]);
    for a in [&vega, &lyra] {
        let text = a.text();
        // Nova, the other name of Star's account, and anything else about the account.
        for private in ["Nova", "email", "account", "\"id\"", "@"] {
            assert!(!text.contains(private), "{private} in {text}");
        }
    }
    // What Vega and Star are to each other isn't on either public profile.
    let p = s
        .send(Method::GET, "/api/profiles/Star", None, Vec::new())
        .await
        .text();
    assert!(!p.contains("Vega"), "{p}");
}

#[tokio::test]
async fn repeating_an_ask_or_an_accept_on_a_second_name_sends_nothing_new() {
    let s = site();
    s.add_name(&s.nova, "Star").await;
    s.add(&s.nova, json!({"name": "Vega", "as": "Star"})).await;
    let again = s.add(&s.nova, json!({"name": "Vega"})).await.json();
    assert_eq!(
        (again["state"].clone(), again["as"].clone()),
        (json!("asked"), json!("Star"))
    );
    s.add(&s.lyra, json!({"name": "Star"})).await;
    let yes = s.add(&s.nova, json!({"name": "Lyra"})).await.json();
    assert_eq!(
        (yes["state"].clone(), yes["as"].clone()),
        (json!("friends"), json!("Star"))
    );
    let retry = s.add(&s.nova, json!({"name": "Lyra"})).await.json();
    assert_eq!(retry["message"], "You and Lyra are already friends.");
    assert_eq!(retry["as"], "Star");
    assert_eq!(names(&retry["list"], "outgoing"), [pair("Vega", "Star")]);
    assert_eq!(s.list(&s.lyra).await["incoming"], json!([]));
    assert_eq!(
        names(&s.list(&s.vega).await, "incoming"),
        [pair("Star", "Vega")]
    );
}

#[tokio::test]
async fn accepting_one_of_two_names_asked_needs_as() {
    let s = site();
    s.add_name(&s.nova, "Star").await;
    s.add(&s.vega, json!({"name": "Nova"})).await;
    s.add(&s.vega, json!({"name": "Star"})).await;
    let a = s.add(&s.nova, json!({"name": "Vega"})).await;
    assert_eq!(
        (a.status, a.code().as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, "as_required")
    );
    assert_eq!(s.list(&s.nova).await["friends"], json!([]));
    let yes = s
        .add(&s.nova, json!({"name": "Vega", "as": "Star"}))
        .await
        .json();
    assert_eq!(
        (yes["state"].clone(), yes["as"].clone()),
        (json!("friends"), json!("Star"))
    );
    assert_eq!(names(&yes["list"], "incoming"), [pair("Vega", "Nova")]);
}

#[tokio::test]
async fn refusals() {
    let s = site();
    s.add_name(&s.nova, "Star").await;
    let cases = [
        (
            json!({"name": "Star"}),
            StatusCode::UNPROCESSABLE_ENTITY,
            "own_name",
        ),
        (
            json!({"name": "Nobody"}),
            StatusCode::NOT_FOUND,
            "no_such_pilot",
        ),
        (
            json!({"name": "x".repeat(65)}),
            StatusCode::NOT_FOUND,
            "no_such_pilot",
        ),
        (
            json!({"name": "Ve\u{7}ga"}),
            StatusCode::NOT_FOUND,
            "no_such_pilot",
        ),
        (
            json!({"name": "Vega", "as": "Lyra"}),
            StatusCode::NOT_FOUND,
            "not_your_name",
        ),
        (
            json!({"name": "Vega", "as": "y".repeat(65)}),
            StatusCode::NOT_FOUND,
            "not_your_name",
        ),
        (
            json!({"name": "Vega", "why": 1}),
            StatusCode::BAD_REQUEST,
            "bad_request",
        ),
        (
            json!({"who": "Vega"}),
            StatusCode::BAD_REQUEST,
            "bad_request",
        ),
    ];
    for (body, status, code) in cases {
        let a = s.add(&s.nova, body.clone()).await;
        assert_eq!((a.status, a.code().as_str()), (status, code), "{body}");
    }
    let rm = [
        ("Vega", StatusCode::NOT_FOUND, "not_friends"),
        ("Star", StatusCode::NOT_FOUND, "not_friends"),
        ("Nobody", StatusCode::NOT_FOUND, "no_such_pilot"),
        ("Vega?as=Lyra", StatusCode::NOT_FOUND, "not_your_name"),
        ("Vega?who=Nova", StatusCode::BAD_REQUEST, "bad_request"),
    ];
    for (path, status, code) in rm {
        let a = s.remove(&s.nova, path).await;
        assert_eq!((a.status, a.code().as_str()), (status, code), "{path}");
    }
    assert_eq!(s.list(&s.vega).await["incoming"], json!([]));
}

#[tokio::test]
async fn removing_ends_withdraws_and_turns_down() {
    let s = site();
    s.add(&s.nova, json!({"name": "Vega"})).await;
    let w = s.remove(&s.nova, "vega").await;
    assert_eq!(w.status, StatusCode::OK, "{}", w.text());
    assert_eq!(w.json()["message"], "Your request to Vega is withdrawn.");
    assert_eq!(w.json()["withdrawn"], 1);
    assert_eq!(s.list(&s.vega).await["incoming"], json!([]));

    s.add(&s.nova, json!({"name": "Vega"})).await;
    let d = s.remove(&s.vega, "Nova").await.json();
    assert_eq!(d["message"], "You turned down Nova's request.");
    assert_eq!(d["list"]["incoming"], json!([]));

    s.add_name(&s.nova, "Star").await;
    for as_name in ["Nova", "Star"] {
        s.add(&s.nova, json!({"name": "Vega", "as": as_name})).await;
        s.add(&s.vega, json!({"name": as_name})).await;
    }
    let e = s.remove(&s.nova, "Vega?as=star").await.json();
    assert_eq!(e["message"], "You and Vega are no longer friends.");
    assert_eq!(names(&e["list"], "friends"), [pair("Vega", "Nova")]);
    assert_eq!(
        names(&s.list(&s.vega).await, "friends"),
        [pair("Nova", "Vega")]
    );
}

#[tokio::test]
async fn a_released_name_takes_its_friendships_with_it() {
    let s = site();
    s.add_name(&s.nova, "Star").await;
    s.add(&s.nova, json!({"name": "Vega", "as": "Star"})).await;
    s.add(&s.vega, json!({"name": "Star"})).await;
    let a = s
        .send(
            Method::DELETE,
            "/api/me/names/Star",
            Some(&s.nova),
            Vec::new(),
        )
        .await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.text());
    assert_eq!(s.list(&s.vega).await["friends"], json!([]));
    assert_eq!(s.list(&s.nova).await["friends"], json!([]));
}

#[tokio::test]
async fn requests_waiting_are_limited() {
    let s = site_with(25, |rl| rl);
    for i in 0..25 {
        let a = s
            .add(&s.nova, json!({ "name": format!("Pilot{i:03}") }))
            .await;
        assert_eq!(a.status, StatusCode::OK, "{}", a.text());
    }
    let over = s.add(&s.nova, json!({"name": "Vega"})).await;
    assert_eq!(
        (over.status, over.code().as_str()),
        (StatusCode::CONFLICT, "request_limit")
    );
    assert_eq!(
        over.json()["error"]["message"],
        "You have 25 requests waiting for an answer; withdraw some first."
    );
}

#[tokio::test]
async fn adds_and_removals_are_rate_limited() {
    let s = site_with(0, |rl| {
        rl.with_limit(
            Scope::FriendAdds,
            Limit {
                burst: 1,
                per_secs: 3600,
            },
        )
        .with_limit(
            Scope::FriendRemovals,
            Limit {
                burst: 1,
                per_secs: 3600,
            },
        )
    });
    let a = s.add(&s.nova, json!({"name": "Nobody"})).await;
    assert_eq!(a.code(), "no_such_pilot", "counted though nobody holds it");
    let a = s.add(&s.nova, json!({"name": "Vega"})).await;
    assert_eq!(
        (a.status, a.code().as_str()),
        (StatusCode::TOO_MANY_REQUESTS, "rate_limited")
    );
    assert_eq!(
        s.list(&s.vega).await["incoming"],
        json!([]),
        "reads aren't limited"
    );
    assert_eq!(
        s.add(&s.vega, json!({"name": "Nova"})).await.status,
        StatusCode::OK,
        "per account"
    );
    assert_eq!(s.remove(&s.vega, "Nova").await.status, StatusCode::OK);
    let r = s.remove(&s.vega, "Nova").await;
    assert_eq!(
        (r.status, r.code().as_str()),
        (StatusCode::TOO_MANY_REQUESTS, "rate_limited")
    );
}

#[tokio::test]
async fn friends_are_limited() {
    let many = Limit {
        burst: 1000,
        per_secs: 3600,
    };
    let s = site_with(200, |rl| rl.with_limit(Scope::FriendAdds, many));
    for (i, p) in s.pilots.iter().enumerate() {
        s.add(p, json!({"name": "Nova"})).await;
        let a = s
            .add(&s.nova, json!({ "name": format!("Pilot{i:03}") }))
            .await;
        assert_eq!(a.json()["state"], "friends", "{}", a.text());
    }
    let count = s.list(&s.nova).await["friends"].as_array().map(Vec::len);
    assert_eq!(count, Some(200));
    s.add(&s.vega, json!({"name": "Nova"})).await;
    // Full: Nova can neither accept Vega's request nor ask Lyra.
    for name in ["Vega", "Lyra"] {
        let a = s.add(&s.nova, json!({ "name": name })).await;
        assert_eq!(
            (a.status, a.code().as_str()),
            (StatusCode::CONFLICT, "friend_limit"),
            "{name}"
        );
        assert_eq!(
            a.json()["error"]["message"],
            "You have 200 friends, the most there can be; remove some first."
        );
    }
}

#[tokio::test]
async fn a_hidden_profile_reads_as_unknown_unless_it_asked() {
    let s = site();
    s.add(&s.vega, json!({"name": "Lyra"})).await;
    let hide = s
        .send(
            Method::POST,
            "/api/admin/profiles/Vega",
            Some(&s.lyra),
            json!({"hidden": true}).to_string().into_bytes(),
        )
        .await;
    assert_eq!(hide.status, StatusCode::OK, "{}", hide.text());
    let ask = s.add(&s.nova, json!({"name": "Vega"})).await;
    assert_eq!(
        (ask.status, ask.code().as_str()),
        (StatusCode::NOT_FOUND, "no_such_pilot")
    );
    let rm = s.remove(&s.nova, "Vega").await;
    assert_eq!(
        (rm.status, rm.code().as_str()),
        (StatusCode::NOT_FOUND, "no_such_pilot")
    );
    let yes = s.add(&s.lyra, json!({"name": "Vega"})).await;
    assert_eq!(yes.json()["state"], "friends", "{}", yes.text());
    let end = s.remove(&s.lyra, "Vega").await;
    assert_eq!(end.status, StatusCode::OK, "a friend can still end it");
}
