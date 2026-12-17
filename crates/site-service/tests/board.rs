//! The features board over HTTP: anyone reads it; signed-in members suggest, vote and edit
//! their own cards while under review; staff (the site's admins) move, merge, remove, edit any
//! card and keep the milestone path. Everyone else asking for a staff action is told it is for
//! staff.

use std::net::SocketAddr;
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
    app: Router,
    nova: String,
    vega: String,
    lyra: String,
    dir: std::path::PathBuf,
}

impl Drop for Site {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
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

/// Nova and Vega are members; Lyra is the site's admin.
fn site_with(limits: impl FnOnce(RateLimiter) -> RateLimiter) -> Site {
    let clock = Arc::new(ManualClock::at(1_800_000_000));
    let accounts = Accounts::in_memory(ORIGIN, clock.clone(), Arc::new(MemoryMailer::new()))
        .expect("accounts");
    let token = |n: &str| {
        accounts
            .sign_up_without_email(n, "correct horse")
            .expect("sign up")
            .token
    };
    let (nova, vega, lyra) = (token("Nova"), token("Vega"), token("Lyra"));
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("site-board-{}-{n}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("dir");
    std::fs::write(dir.join("admins"), "Lyra\n").expect("admins");
    let admins = Arc::new(Admins::load(&dir.join("admins"), &accounts).expect("admin file"));
    let state = AppState::new(
        accounts,
        limits(RateLimiter::new(clock.clone())),
        clock,
        ORIGIN,
        false,
        true,
    )
    .with_admins(admins);
    Site {
        app: router(state),
        nova,
        vega,
        lyra,
        dir,
    }
}

fn site() -> Site {
    site_with(|rl| rl)
}

impl Site {
    async fn send(
        &self,
        method: Method,
        path: &str,
        who: Option<&str>,
        body: Option<Value>,
    ) -> Answer {
        let mut b = Request::builder()
            .method(method)
            .uri(path)
            .header(header::ORIGIN, ORIGIN);
        if let Some(s) = who {
            b = b.header(header::COOKIE, format!("{COOKIE}={s}"));
        }
        let mut req = match body {
            Some(v) => b
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(v.to_string())),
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
            body: serde_json::from_slice(&bytes)
                .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into())),
        }
    }
}

impl Site {
    async fn suggest(&self, who: &str, title: &str) -> i64 {
        let a = self
            .send(
                Method::POST,
                "/api/board",
                Some(who),
                Some(json!({"title": title})),
            )
            .await;
        assert_eq!(a.status, StatusCode::OK, "{}", a.body);
        a.body["card"]["id"].as_i64().expect("id")
    }
    async fn vote(&self, who: &str, id: i64, v: i64) -> Answer {
        self.send(
            Method::POST,
            "/api/board/vote",
            Some(who),
            Some(json!({"id": id, "vote": v})),
        )
        .await
    }
    async fn edit(&self, who: &str, id: i64, title: &str) -> Answer {
        self.send(
            Method::POST,
            "/api/board/edit",
            Some(who),
            Some(json!({"id": id, "title": title})),
        )
        .await
    }
    async fn board(&self, who: Option<&str>) -> Value {
        let a = self.send(Method::GET, "/api/board", who, None).await;
        assert_eq!(a.status, StatusCode::OK, "{}", a.body);
        a.body
    }
}

#[tokio::test]
async fn anyone_reads_the_board_and_a_viewer_is_told_what_it_may_do() {
    let s = site();
    let b = s.board(None).await;
    assert_eq!(b["me"], Value::Null);
    assert_eq!(b["staff"], false);
    assert_eq!(
        b["columns"],
        json!(["suggested", "planned", "progress", "shipped", "declined"])
    );
    assert_eq!(b["cards"], json!([]));
    assert_eq!(b["milestones"].as_array().map(Vec::len), Some(5));
    assert_eq!(b["milestones"][0]["state"], "now");
    assert_eq!(
        b["max"],
        json!({"title": 100, "body": 1000, "note": 140, "milestones": 12})
    );

    let a = s
        .send(
            Method::POST,
            "/api/board",
            Some(&s.nova),
            Some(json!({"title": "  Zone HUD  ", "body": "Gauges\r\nfrom the zone"})),
        )
        .await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    assert_eq!(a.body["message"], "Thanks: it's on the board.");
    let c = &a.body["card"];
    assert_eq!(c["title"], "Zone HUD");
    assert_eq!(c["body"], "Gauges\nfrom the zone");
    assert_eq!(c["author"], "Nova");
    assert_eq!(c["status"], "suggested");
    assert_eq!(
        (c["up"].clone(), c["down"].clone(), c["net"].clone()),
        (json!(1), json!(0), json!(1))
    );
    assert_eq!(c["myVote"], 1);
    assert_eq!(c["merged"], json!([]));
    assert_eq!(c["canEdit"], true);
    assert_eq!(c["canVote"], true);
    assert!(c["created"].as_i64().is_some() && c["updated"].as_i64().is_some());

    let b = s.board(Some(&s.nova)).await;
    assert_eq!(b["me"], "Nova");
    assert_eq!(b["cards"][0]["myVote"], 1);
    let b = s.board(Some(&s.vega)).await;
    assert_eq!(b["cards"][0]["myVote"], 0);
    assert_eq!(b["cards"][0]["canEdit"], false, "not Vega's");
    let b = s.board(Some(&s.lyra)).await;
    assert_eq!(b["staff"], true);
    assert_eq!(b["cards"][0]["canEdit"], true, "staff edit any card");
    let b = s.board(None).await;
    assert_eq!(b["cards"][0]["myVote"], 0);
    assert_eq!(b["cards"][0]["canEdit"], false);
}

#[tokio::test]
async fn changes_need_a_session_and_a_readable_body() {
    let s = site();
    let a = s
        .send(
            Method::POST,
            "/api/board",
            None,
            Some(json!({"title": "Signed out idea"})),
        )
        .await;
    assert_eq!(a.status, StatusCode::UNAUTHORIZED);
    assert_eq!(a.code(), "not_signed_in");
    let a = s
        .send(
            Method::POST,
            "/api/board/vote",
            Some(&s.nova),
            Some(json!({"id": "one"})),
        )
        .await;
    assert_eq!(a.status, StatusCode::BAD_REQUEST);
    assert_eq!(a.code(), "bad_request");
    let a = s
        .send(
            Method::POST,
            "/api/board",
            Some(&s.nova),
            Some(json!({"title": "hi"})),
        )
        .await;
    assert_eq!(a.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(a.code(), "invalid_card");
    assert_eq!(
        a.body["error"]["message"],
        "Give it a short title (a few words)."
    );
}

#[tokio::test]
async fn members_vote_once_each_and_voting_closes_when_a_card_ships() {
    let s = site();
    let id = s.suggest(&s.nova, "Voice phrases from the zone").await;
    let a = s.vote(&s.vega, id, 1).await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    assert_eq!(a.body["message"], "Voted.");
    assert_eq!(a.body["card"]["up"], 2);
    assert_eq!(a.body["card"]["myVote"], 1);
    let a = s.vote(&s.vega, id, -1).await;
    assert_eq!(
        (a.body["card"]["up"].clone(), a.body["card"]["down"].clone()),
        (json!(1), json!(1))
    );
    let a = s.vote(&s.vega, id, 0).await;
    assert_eq!(a.body["message"], "Vote taken back.");
    assert_eq!(a.body["card"]["myVote"], 0);
    let a = s.vote(&s.vega, id, 2).await;
    assert_eq!(a.status, StatusCode::UNPROCESSABLE_ENTITY);
    let a = s
        .send(
            Method::POST,
            "/api/board/vote",
            Some(&s.vega),
            Some(json!({"id": 999, "vote": 1})),
        )
        .await;
    assert_eq!(a.status, StatusCode::NOT_FOUND);
    assert_eq!(a.code(), "no_such_card");

    let a = s
        .send(
            Method::POST,
            "/api/board/move",
            Some(&s.lyra),
            Some(json!({"id": id, "status": "shipped", "note": "Shipped in client 0.9"})),
        )
        .await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    assert_eq!(a.body["card"]["canVote"], false);
    let a = s.vote(&s.vega, id, 1).await;
    assert_eq!(a.status, StatusCode::CONFLICT);
    assert_eq!(a.code(), "voting_closed");
}

#[tokio::test]
async fn only_staff_move_merge_remove_and_keep_the_milestones() {
    let s = site();
    let keep = s.suggest(&s.nova, "Zone HUD").await;
    let dup = s.suggest(&s.vega, "Let zones draw the HUD").await;
    let calls = [
        (
            "/api/board/move",
            json!({"id": keep, "status": "planned", "note": ""}),
        ),
        ("/api/board/merge", json!({"id": dup, "into": keep})),
        ("/api/board/remove", json!({"id": dup})),
        ("/api/board/milestones", json!({"milestones": []})),
    ];
    for (path, body) in &calls {
        let a = s
            .send(Method::POST, path, Some(&s.nova), Some(body.clone()))
            .await;
        assert_eq!(a.status, StatusCode::FORBIDDEN, "{path}: {}", a.body);
        assert_eq!(a.code(), "staff_only", "{path}");
        assert_eq!(
            a.body["error"]["message"],
            "Only the site's staff can do that."
        );
    }
    let b = s.board(None).await;
    assert_eq!(
        b["cards"].as_array().map(Vec::len),
        Some(2),
        "nothing changed"
    );
    assert_eq!(b["milestones"].as_array().map(Vec::len), Some(5));

    let a = s
        .send(
            Method::POST,
            "/api/board/move",
            Some(&s.lyra),
            Some(json!({"id": keep, "status": "progress", "note": "Started"})),
        )
        .await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    assert_eq!(a.body["message"], "Moved.");
    assert_eq!(
        (
            a.body["card"]["status"].clone(),
            a.body["card"]["note"].clone()
        ),
        (json!("progress"), json!("Started"))
    );

    let a = s
        .send(
            Method::POST,
            "/api/board/merge",
            Some(&s.lyra),
            Some(json!({"id": dup, "into": keep})),
        )
        .await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    assert_eq!(a.body["message"], format!("Merged into #{keep}."));
    assert_eq!(a.body["card"]["id"], keep);
    assert_eq!(a.body["card"]["up"], 2, "Vega's vote came along");
    assert_eq!(
        a.body["card"]["merged"],
        json!([{"id": dup, "title": "Let zones draw the HUD"}])
    );
    let a = s
        .send(
            Method::POST,
            "/api/board/merge",
            Some(&s.lyra),
            Some(json!({"id": keep, "into": dup})),
        )
        .await;
    assert_eq!(a.status, StatusCode::NOT_FOUND);
    assert_eq!(
        a.body["error"]["message"],
        format!("There is no card #{dup} on the board.")
    );

    let a = s
        .send(
            Method::POST,
            "/api/board/remove",
            Some(&s.lyra),
            Some(json!({"id": keep})),
        )
        .await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    assert_eq!(a.body["message"], "Removed.");
    assert_eq!(s.board(None).await["cards"], json!([]));

    let a = s
        .send(
            Method::POST,
            "/api/board/milestones",
            Some(&s.lyra),
            Some(json!({"milestones": [
                {"title": "Spec", "state": "done", "note": "v1 agreed"},
                {"title": "  ", "state": "next"},
                {"title": "HUD", "state": "now"}
            ]})),
        )
        .await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    let want = json!([
        {"title": "Spec", "state": "done", "note": "v1 agreed"},
        {"title": "HUD", "state": "now", "note": ""}
    ]);
    assert_eq!(a.body["milestones"], want);
    assert_eq!(s.board(None).await["milestones"], want);
    let a = s
        .send(
            Method::POST,
            "/api/board/milestones",
            Some(&s.lyra),
            Some(json!({"milestones": [{"title": "Later", "state": "someday"}]})),
        )
        .await;
    assert_eq!(a.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        a.body["error"]["message"],
        "Each milestone is done, now or next."
    );
}

#[tokio::test]
async fn authors_edit_while_under_review_and_staff_any_time() {
    let s = site();
    let id = s.suggest(&s.nova, "Typo in titel").await;
    let a = s.edit(&s.vega, id, "Hijacked").await;
    assert_eq!(a.status, StatusCode::FORBIDDEN);
    assert_eq!(a.code(), "not_yours");
    let a = s.edit(&s.nova, id, "Typo in title").await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    assert_eq!(a.body["message"], "Saved.");
    assert_eq!(a.body["card"]["title"], "Typo in title");
    s.send(
        Method::POST,
        "/api/board/move",
        Some(&s.lyra),
        Some(json!({"id": id, "status": "planned"})),
    )
    .await;
    let a = s.edit(&s.nova, id, "Changed after planning").await;
    assert_eq!(a.status, StatusCode::FORBIDDEN);
    assert_eq!(
        a.body["error"]["message"],
        "Staff have picked it up: ask them to change it."
    );
    let a = s.edit(&s.lyra, id, "Staff wording").await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    assert_eq!(a.body["card"]["title"], "Staff wording");
}

#[tokio::test]
async fn staff_put_new_cards_in_any_column_and_members_cannot() {
    let s = site();
    let a = s
        .send(
            Method::POST,
            "/api/board",
            Some(&s.nova),
            Some(json!({"title": "Planned already", "status": "planned"})),
        )
        .await;
    assert_eq!(a.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        a.body["error"]["message"],
        "New suggestions start under review."
    );
    let a = s
        .send(
            Method::POST,
            "/api/board",
            Some(&s.lyra),
            Some(json!({"title": "Roadmap item", "status": "planned"})),
        )
        .await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    assert_eq!(a.body["card"]["status"], "planned");
}

#[tokio::test]
async fn suggestions_votes_and_reads_are_limited() {
    let s = site_with(|rl| {
        rl.with_limit(
            Scope::PublicBoard,
            Limit {
                burst: 2,
                per_secs: 60,
            },
        )
        .with_limit(
            Scope::BoardVotes,
            Limit {
                burst: 1,
                per_secs: 60,
            },
        )
    });
    for _ in 0..2 {
        assert_eq!(
            s.send(Method::GET, "/api/board", None, None).await.status,
            StatusCode::OK
        );
    }
    let a = s.send(Method::GET, "/api/board", None, None).await;
    assert_eq!(a.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(a.code(), "rate_limited");

    let id = s.suggest(&s.nova, "Idea one").await;
    s.suggest(&s.nova, "Idea two").await;
    s.suggest(&s.nova, "Idea three").await;
    let a = s
        .send(
            Method::POST,
            "/api/board",
            Some(&s.nova),
            Some(json!({"title": "Idea four"})),
        )
        .await;
    assert_eq!(a.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(a.code(), "suggest_limit");
    assert_eq!(
        a.body["error"]["message"],
        "A few suggestions at a time: try again in a few minutes."
    );
    for i in 0..5 {
        s.suggest(&s.lyra, &format!("Staff item {i}")).await; // staff are not held to it
    }

    assert_eq!(s.vote(&s.vega, id, 1).await.status, StatusCode::OK);
    let a = s.vote(&s.vega, id, 1).await;
    assert_eq!(a.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(a.code(), "rate_limited");
}

#[tokio::test]
async fn changes_from_another_origin_are_refused() {
    let s = site();
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/board")
        .header(header::ORIGIN, "https://elsewhere.example.org")
        .header(header::COOKIE, format!("{COOKIE}={}", s.nova))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(json!({"title": "Cross-site idea"}).to_string()))
        .expect("request");
    let mut req = req;
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([192, 0, 2, 9], 40000))));
    let res = s.app.clone().oneshot(req).await.expect("response");
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    assert_eq!(s.board(None).await["cards"], json!([]));
}
