//! The Armory over HTTP: an account keeps, reads, replaces and removes its own game modes; nobody
//! else can see or touch them; bad modes, the limit and the rate limit are refused plainly.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use site_accounts::armory::MODES_PER_ACCOUNT;
use site_accounts::{Accounts, ManualClock, MemoryMailer};
use site_service::ratelimit::{Limit, RateLimiter, Scope};
use site_service::{AppState, router};
use tower::ServiceExt;

const ORIGIN: &str = "https://example.org";
const COOKIE: &str = "__Host-fsid";

struct Site {
    app: Router,
    nova: String,
    vega: String,
}

fn site_with(limits: impl FnOnce(RateLimiter) -> RateLimiter) -> Site {
    let clock = Arc::new(ManualClock::at(1_800_000_000));
    let accounts = Accounts::in_memory(ORIGIN, clock.clone(), Arc::new(MemoryMailer::new()))
        .expect("accounts");
    let nova = accounts
        .sign_up_without_email("Nova", "correct horse")
        .expect("nova");
    accounts.add_name(&nova.token, "Red Five").expect("name");
    let vega = accounts
        .sign_up_without_email("Vega", "battery staple")
        .expect("vega");
    let state = AppState::new(
        accounts,
        limits(RateLimiter::new(clock.clone())),
        clock,
        ORIGIN,
        false,
        true,
    );
    Site {
        app: router(state),
        nova: nova.token,
        vega: vega.token,
    }
}

fn site() -> Site {
    site_with(|rl| rl)
}

struct Answer {
    status: StatusCode,
    body: Value,
}

impl Answer {
    fn code(&self) -> &str {
        self.body["error"]["code"].as_str().unwrap_or("")
    }
}

impl Site {
    async fn send(
        &self,
        method: Method,
        path: &str,
        who: Option<&str>,
        body: Option<Value>,
    ) -> Answer {
        self.raw(method, path, who, body.map(|v| v.to_string()))
            .await
    }

    async fn raw(
        &self,
        method: Method,
        path: &str,
        who: Option<&str>,
        body: Option<String>,
    ) -> Answer {
        let mut b = Request::builder()
            .method(method)
            .uri(path)
            .header(header::ORIGIN, ORIGIN);
        if let Some(s) = who {
            b = b.header(header::COOKIE, format!("{COOKIE}={s}"));
        }
        let mut req = match body {
            Some(t) => b
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(t)),
            None => b.body(Body::empty()),
        }
        .expect("request");
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([192, 0, 2, 9], 40000))));
        let res = self.app.clone().oneshot(req).await.expect("response");
        let status = res.status();
        let bytes = res.into_body().collect().await.expect("body").to_bytes();
        Answer {
            status,
            body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        }
    }

    async fn save(&self, who: &str, m: Value) -> Answer {
        self.send(Method::POST, "/api/me/armory", Some(who), Some(m))
            .await
    }
}

fn mode(name: &str) -> Value {
    json!({
        "format": "foundation.mode/1",
        "name": name,
        "made_by": "red five",
        "feature": {"id": "foundation.duel", "version": "0.2.0"},
        "settings": {"rounds": 3, "sudden_death": true, "box": [1, 2, 30, 40]},
        "placed": {"map_sha256": "ab".repeat(32), "settings": {"spawn": [5, 6]}},
        "graphics": {"flag": {"from": "foundry", "id": "f-12", "name": "Gold flag"}, "beacon": {"from": "stock"}},
    })
}

#[tokio::test]
async fn an_account_keeps_reads_replaces_and_removes_its_own_modes() {
    let s = site();
    let a = s.save(&s.nova, mode(" Fast duel ")).await;
    assert_eq!(a.status, StatusCode::CREATED, "{}", a.body);
    let id = a.body["id"].as_str().expect("id").to_owned();
    assert_eq!(id.len(), 16);
    assert_eq!(a.body["kind"], "mode");
    assert_eq!(a.body["name"], "Fast duel");
    assert_eq!(
        a.body["made_by"], "Red Five",
        "credited as the account spells it"
    );
    assert_eq!(
        a.body["feature"],
        json!({"id": "foundation.duel", "version": "0.2.0"})
    );
    assert_eq!(a.body["mode"]["settings"]["box"], json!([1, 2, 30, 40]));

    let second = s.save(&s.nova, mode("Long duel")).await;
    assert_eq!(second.status, StatusCode::CREATED);

    let list = s
        .send(Method::GET, "/api/me/armory?kind=mode", Some(&s.nova), None)
        .await;
    assert_eq!(list.status, StatusCode::OK);
    let items = list.body["items"].as_array().expect("items");
    assert_eq!(items.len(), 2);
    assert!(
        items.iter().all(|i| i.get("mode").is_none()),
        "a list has no bodies"
    );
    assert_eq!(list.body["limits"]["modes"], MODES_PER_ACCOUNT);

    let path = format!("/api/me/armory/{id}");
    let read = s.send(Method::GET, &path, Some(&s.nova), None).await;
    assert_eq!(read.status, StatusCode::OK);
    assert_eq!(
        read.body["mode"]["placed"]["settings"]["spawn"],
        json!([5, 6])
    );
    assert_eq!(
        read.body["mode"]["graphics"],
        json!({"flag": {"from": "foundry", "id": "f-12", "name": "Gold flag"}, "beacon": {"from": "stock"}})
    );
    let mut bad = mode("Bad picks");
    bad["graphics"]["flag"] = json!({"from": "web", "id": "x"});
    let refused = s.save(&s.nova, bad).await;
    assert_eq!(
        (refused.status, refused.code()),
        (StatusCode::UNPROCESSABLE_ENTITY, "invalid_item"),
        "{}",
        refused.body
    );

    // Rename (a replace with a new name) and change a setting; the id and first-kept time stay.
    let mut changed = mode("Fast duel, best of five");
    changed["settings"]["rounds"] = json!(5);
    changed["made_by"] = json!("Nova");
    let put = s
        .send(Method::PUT, &path, Some(&s.nova), Some(changed))
        .await;
    assert_eq!(put.status, StatusCode::OK, "{}", put.body);
    assert_eq!(put.body["id"], id.as_str());
    assert_eq!(put.body["name"], "Fast duel, best of five");
    assert_eq!(put.body["made_by"], "Nova");
    assert_eq!(put.body["created_at"], a.body["created_at"]);
    let read = s.send(Method::GET, &path, Some(&s.nova), None).await;
    assert_eq!(read.body["mode"]["settings"]["rounds"], 5);

    let del = s.send(Method::DELETE, &path, Some(&s.nova), None).await;
    assert_eq!(del.status, StatusCode::NO_CONTENT);
    let gone = s.send(Method::GET, &path, Some(&s.nova), None).await;
    assert_eq!(
        (gone.status, gone.code()),
        (StatusCode::NOT_FOUND, "no_such_item")
    );
    let list = s
        .send(Method::GET, "/api/me/armory", Some(&s.nova), None)
        .await;
    assert_eq!(list.body["items"].as_array().expect("items").len(), 1);
}

#[tokio::test]
async fn nobody_else_can_see_or_touch_an_accounts_items() {
    let s = site();
    let a = s.save(&s.nova, mode("Mine")).await;
    let path = format!("/api/me/armory/{}", a.body["id"].as_str().expect("id"));
    let missing = "/api/me/armory/AAAAAAAAAAAAAAAA";

    for (method, with_body) in [
        (Method::GET, false),
        (Method::PUT, true),
        (Method::DELETE, false),
    ] {
        let body = with_body.then(|| {
            let mut m = mode("Theirs now");
            m["made_by"] = json!("Vega");
            m
        });
        let theirs = s
            .send(method.clone(), &path, Some(&s.vega), body.clone())
            .await;
        let nothing = s.send(method.clone(), missing, Some(&s.vega), body).await;
        assert_eq!(
            (theirs.status, theirs.code()),
            (StatusCode::NOT_FOUND, "no_such_item"),
            "{method}"
        );
        assert_eq!(
            theirs.body, nothing.body,
            "{method}: the same as an id that does not exist"
        );
    }
    let list = s
        .send(Method::GET, "/api/me/armory", Some(&s.vega), None)
        .await;
    assert_eq!(list.body["items"], json!([]));
    let still = s.send(Method::GET, &path, Some(&s.nova), None).await;
    assert_eq!(still.body["name"], "Mine");

    // Signed out, nothing.
    for (method, p) in [
        (Method::GET, "/api/me/armory"),
        (Method::GET, path.as_str()),
        (Method::DELETE, path.as_str()),
    ] {
        let a = s.send(method, p, None, None).await;
        assert_eq!(
            (a.status, a.code()),
            (StatusCode::UNAUTHORIZED, "not_signed_in")
        );
    }
    let a = s.save("not-a-session", mode("x")).await;
    assert_eq!(a.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn bad_modes_are_refused_with_a_code_and_a_reason() {
    let s = site();
    let cases: Vec<(&str, Value)> = vec![
        ("unknown member", {
            let mut m = mode("x");
            m["script"] = json!("os.exit()");
            m
        }),
        ("another account's name", {
            let mut m = mode("x");
            m["made_by"] = json!("Vega");
            m
        }),
        ("no feature", {
            let mut m = mode("x");
            m.as_object_mut().unwrap().remove("feature");
            m
        }),
        ("bad feature id", {
            let mut m = mode("x");
            m["feature"]["id"] = json!("../../etc");
            m
        }),
        ("bad version", {
            let mut m = mode("x");
            m["feature"]["version"] = json!("latest");
            m
        }),
        ("no name", mode("   ")),
        ("wrong format", {
            let mut m = mode("x");
            m["format"] = json!("foundation.mode/9");
            m
        }),
        ("object setting", {
            let mut m = mode("x");
            m["settings"]["rounds"] = json!({"a": 1});
            m
        }),
    ];
    for (what, m) in cases {
        let a = s.save(&s.nova, m).await;
        assert_eq!(
            (a.status, a.code()),
            (StatusCode::UNPROCESSABLE_ENTITY, "invalid_item"),
            "{what}"
        );
        let message = a.body["error"]["message"].as_str().unwrap_or("");
        assert!(!message.is_empty(), "{what}");
        match what {
            "bad feature id" => assert_eq!(
                message,
                "A bundle id is 1 to 64 of a-z, 0-9, '.', '_' and '-'."
            ),
            "no feature" => assert_eq!(
                message,
                "A game mode names its bundle in \"feature\": {\"id\": …, \"version\": …}."
            ),
            "bad version" => assert_eq!(
                message,
                "A bundle version is major.minor.patch, like 1.2.0."
            ),
            _ => {}
        }
    }
    let a = s
        .raw(
            Method::POST,
            "/api/me/armory",
            Some(&s.nova),
            Some("{not json".into()),
        )
        .await;
    assert_eq!(
        (a.status, a.code()),
        (StatusCode::BAD_REQUEST, "bad_request")
    );
    let mut big = mode("x");
    big["settings"]["title"] = json!("t".repeat(20 * 1024));
    let a = s.save(&s.nova, big).await;
    assert_eq!(
        (a.status, a.code()),
        (StatusCode::PAYLOAD_TOO_LARGE, "too_large"),
        "{}",
        a.body
    );
    let a = s
        .send(Method::GET, "/api/me/armory?kind=ship", Some(&s.nova), None)
        .await;
    assert_eq!(a.status, StatusCode::BAD_REQUEST);
    let list = s
        .send(Method::GET, "/api/me/armory", Some(&s.nova), None)
        .await;
    assert_eq!(list.body["items"], json!([]), "nothing bad was kept");
}

#[tokio::test]
async fn an_armory_holds_at_most_the_limit_and_a_full_one_can_still_change() {
    let s = site_with(|rl| {
        rl.with_limit(
            Scope::Armory,
            Limit {
                burst: 1000,
                per_secs: 3600,
            },
        )
    });
    let mut last = String::new();
    for i in 0..MODES_PER_ACCOUNT {
        let a = s.save(&s.nova, mode(&format!("Mode {i}"))).await;
        assert_eq!(a.status, StatusCode::CREATED, "{i}");
        last = a.body["id"].as_str().expect("id").to_owned();
    }
    let a = s.save(&s.nova, mode("One too many")).await;
    assert_eq!((a.status, a.code()), (StatusCode::CONFLICT, "armory_full"));
    let put = s
        .send(
            Method::PUT,
            &format!("/api/me/armory/{last}"),
            Some(&s.nova),
            Some(mode("Renamed")),
        )
        .await;
    assert_eq!(put.status, StatusCode::OK, "replacing at the limit works");
    let del = s
        .send(
            Method::DELETE,
            &format!("/api/me/armory/{last}"),
            Some(&s.nova),
            None,
        )
        .await;
    assert_eq!(del.status, StatusCode::NO_CONTENT);
    assert_eq!(
        s.save(&s.nova, mode("Room again")).await.status,
        StatusCode::CREATED
    );
    // Another account has its own room.
    assert_eq!(
        s.save(&s.vega, {
            let mut m = mode("Vega's");
            m["made_by"] = json!("Vega");
            m
        })
        .await
        .status,
        StatusCode::CREATED
    );
}

#[tokio::test]
async fn armory_changes_are_rate_limited_per_account_and_reads_are_not() {
    let s = site_with(|rl| {
        rl.with_limit(
            Scope::Armory,
            Limit {
                burst: 2,
                per_secs: 3600,
            },
        )
    });
    assert_eq!(s.save(&s.nova, mode("a")).await.status, StatusCode::CREATED);
    assert_eq!(s.save(&s.nova, mode("b")).await.status, StatusCode::CREATED);
    let a = s.save(&s.nova, mode("c")).await;
    assert_eq!(
        (a.status, a.code()),
        (StatusCode::TOO_MANY_REQUESTS, "rate_limited")
    );
    for _ in 0..5 {
        let r = s
            .send(Method::GET, "/api/me/armory", Some(&s.nova), None)
            .await;
        assert_eq!(r.status, StatusCode::OK);
    }
    let mut v = mode("v");
    v["made_by"] = json!("Vega");
    assert_eq!(
        s.save(&s.vega, v).await.status,
        StatusCode::CREATED,
        "another account's bucket"
    );
}

#[tokio::test]
async fn writes_from_another_site_are_refused() {
    let s = site();
    let mut b = Request::builder()
        .method(Method::POST)
        .uri("/api/me/armory")
        .header(header::ORIGIN, "https://elsewhere.example")
        .header(header::COOKIE, format!("{COOKIE}={}", s.nova))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(mode("x").to_string()))
        .expect("request");
    b.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([192, 0, 2, 9], 40000))));
    let res = s.app.clone().oneshot(b).await.expect("response");
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
}
