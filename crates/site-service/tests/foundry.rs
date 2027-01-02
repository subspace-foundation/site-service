//! The Foundry over HTTP: an owner shares an Armory item and stops sharing it; anyone browses;
//! a signed-in account keeps a copy or reports; staff (the site's admins) see reports, dismiss
//! them and take items down. Staff routes are a plain 404 for everyone else.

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
    orion: String,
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

/// Nova, Vega and Orion are members; Lyra is the site's admin.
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
    let (nova, vega, orion, lyra) = (token("Nova"), token("Vega"), token("Orion"), token("Lyra"));
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("site-foundry-{}-{n}", std::process::id()));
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
        orion,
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

    /// Saves a mode credited to `by` and returns its Armory id.
    async fn save(&self, who: &str, name: &str, by: &str) -> String {
        let a = self
            .send(
                Method::POST,
                "/api/me/armory",
                Some(who),
                Some(mode(name, by)),
            )
            .await;
        assert_eq!(a.status, StatusCode::CREATED, "{}", a.body);
        a.body["id"].as_str().expect("id").to_owned()
    }

    /// Shares an Armory item and returns its Foundry id.
    async fn share(&self, who: &str, id: &str) -> String {
        let a = self
            .send(
                Method::POST,
                &format!("/api/me/armory/{id}/share"),
                Some(who),
                None,
            )
            .await;
        assert_eq!(a.status, StatusCode::OK, "{}", a.body);
        a.body["fid"].as_str().expect("fid").to_owned()
    }

    async fn missing(&self, who: Option<&str>) -> Answer {
        self.send(Method::GET, "/api/no-such-path", who, None).await
    }
}

fn mode(name: &str, by: &str) -> Value {
    json!({
        "format": "foundation.mode/1",
        "name": name,
        "made_by": by,
        "feature": {"id": "foundation.duel", "version": "0.2.0"},
        "settings": {"rounds": 3},
        "graphics": {"flag": {"from": "mine", "id": "AbCdEfGh12345678", "name": "Gold flag"}},
    })
}

#[tokio::test]
async fn an_owner_shares_anyone_browses_and_stopping_hides_it() {
    let s = site();
    let id = s.save(&s.nova, "Fast duel", "Nova").await;
    let a = s
        .send(
            Method::POST,
            &format!("/api/me/armory/{id}/share"),
            Some(&s.vega),
            None,
        )
        .await;
    assert_eq!(
        (a.status, a.code()),
        (StatusCode::NOT_FOUND, "no_such_item"),
        "not Vega's"
    );
    let fid = s.share(&s.nova, &id).await;

    let mine = s
        .send(
            Method::GET,
            &format!("/api/me/armory/{id}"),
            Some(&s.nova),
            None,
        )
        .await;
    assert_eq!(mine.body["shared"]["fid"], fid.as_str());
    assert_eq!(mine.body["shared"]["state"], "shared");

    let list = s.send(Method::GET, "/api/foundry", None, None).await;
    assert_eq!(list.status, StatusCode::OK, "{}", list.body);
    assert_eq!(list.body["items"][0]["fid"], fid.as_str());
    assert_eq!(list.body["items"][0]["made_by"], "Nova");
    assert_eq!(list.body["next"], Value::Null);
    assert!(
        list.body["items"][0].get("mine").is_none(),
        "nothing personal when signed out"
    );
    let filtered = s
        .send(
            Method::GET,
            "/api/foundry?kind=mode&feature=foundation.ctf",
            None,
            None,
        )
        .await;
    assert_eq!(filtered.body["items"], json!([]));
    for bad in [
        "?kind=sound",
        "?page=0",
        "?feature=Not%20An%20Id",
        "?order=new",
    ] {
        let a = s
            .send(Method::GET, &format!("/api/foundry{bad}"), None, None)
            .await;
        assert_eq!(a.status, StatusCode::BAD_REQUEST, "{bad}");
        let message = &a.body["error"]["message"];
        match bad {
            "?feature=Not%20An%20Id" => assert_eq!(message, "That is not a bundle id."),
            "?order=new" => assert_eq!(
                message,
                "The listing takes ?kind=mode, ?feature=<bundle id>, ?made_by=<pilot name>, ?q=<words>, ?sort=new or kept, and ?page=<n>."
            ),
            _ => {}
        }
    }

    let one = s
        .send(
            Method::GET,
            &format!("/api/foundry/{fid}"),
            Some(&s.nova),
            None,
        )
        .await;
    assert_eq!(one.body["mode"]["settings"]["rounds"], 3);
    assert_eq!(
        one.body["mode"]["graphics"]["flag"],
        json!({"from": "mine", "id": "AbCdEfGh12345678", "name": "Gold flag"}),
        "a share carries the graphics picks as they are"
    );
    assert_eq!(one.body["mine"], true);

    let a = s
        .send(
            Method::DELETE,
            &format!("/api/me/armory/{id}/share"),
            Some(&s.nova),
            None,
        )
        .await;
    assert_eq!(a.status, StatusCode::NO_CONTENT);
    let gone = s
        .send(Method::GET, &format!("/api/foundry/{fid}"), None, None)
        .await;
    assert_eq!(
        (gone.status, gone.code()),
        (StatusCode::NOT_FOUND, "not_shared")
    );
    let gone = s
        .send(Method::GET, "/api/foundry/../../etc", None, None)
        .await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_member_keeps_a_copy_once_and_sharing_needs_their_own_credit() {
    let s = site();
    let fid = s
        .share(&s.nova, &s.save(&s.nova, "Fast duel", "Nova").await)
        .await;
    let keep = format!("/api/foundry/{fid}/keep");
    let a = s.send(Method::POST, &keep, None, None).await;
    assert_eq!(a.status, StatusCode::UNAUTHORIZED);
    let a = s.send(Method::POST, &keep, Some(&s.nova), None).await;
    assert_eq!((a.status, a.code()), (StatusCode::CONFLICT, "own_item"));
    let a = s.send(Method::POST, &keep, Some(&s.vega), None).await;
    assert_eq!(a.status, StatusCode::CREATED, "{}", a.body);
    assert_eq!(a.body["made_by"], "Nova");
    assert_eq!(a.body["kept_from"], fid.as_str());
    let copy = a.body["id"].as_str().expect("id").to_owned();
    let read = s
        .send(
            Method::GET,
            &format!("/api/me/armory/{copy}"),
            Some(&s.vega),
            None,
        )
        .await;
    assert_eq!(
        read.body["mode"]["graphics"]["flag"]["name"], "Gold flag",
        "a kept copy too"
    );
    let a = s.send(Method::POST, &keep, Some(&s.vega), None).await;
    assert_eq!((a.status, a.code()), (StatusCode::CONFLICT, "already_kept"));
    let list = s
        .send(Method::GET, "/api/foundry", Some(&s.vega), None)
        .await;
    assert_eq!(list.body["items"][0]["kept"], copy.as_str());
    assert_eq!(list.body["items"][0]["mine"], false);

    let a = s
        .send(
            Method::POST,
            &format!("/api/me/armory/{copy}/share"),
            Some(&s.vega),
            None,
        )
        .await;
    assert_eq!(
        (a.status, a.code()),
        (StatusCode::UNPROCESSABLE_ENTITY, "invalid_item")
    );
}

#[tokio::test]
async fn reports_reach_staff_and_staff_routes_are_a_plain_404_for_everyone_else() {
    let s = site();
    let fid = s
        .share(&s.nova, &s.save(&s.nova, "Fast duel", "Nova").await)
        .await;
    let report = format!("/api/foundry/{fid}/report");
    let a = s
        .send(
            Method::POST,
            &report,
            Some(&s.vega),
            Some(json!({"reason": "boring"})),
        )
        .await;
    assert_eq!(
        (a.status, a.code()),
        (StatusCode::UNPROCESSABLE_ENTITY, "invalid_report")
    );
    let a = s
        .send(
            Method::POST,
            &report,
            Some(&s.vega),
            Some(json!({"reason": "spam", "note": "posted ten times"})),
        )
        .await;
    assert_eq!(a.status, StatusCode::ACCEPTED, "{}", a.body);
    let a = s
        .send(
            Method::POST,
            &report,
            Some(&s.vega),
            Some(json!({"reason": "spam"})),
        )
        .await;
    assert_eq!(
        (a.status, a.code()),
        (StatusCode::CONFLICT, "already_reported")
    );

    for who in [None, Some(s.nova.as_str()), Some(s.vega.as_str())] {
        let missing = s.missing(who).await;
        for (m, path, body) in [
            (Method::GET, "/api/admin/foundry/reports".to_string(), None),
            (
                Method::POST,
                format!("/api/admin/foundry/{fid}/takedown"),
                Some(json!({"reason": "x"})),
            ),
            (
                Method::POST,
                "/api/admin/foundry/reports/AAAAAAAAAAAAAAAA/dismiss".into(),
                None,
            ),
        ] {
            let a = s.send(m, &path, who, body).await;
            assert_eq!(
                (a.status, &a.body),
                (missing.status, &missing.body),
                "{path}"
            );
        }
    }

    let r = s
        .send(
            Method::GET,
            "/api/admin/foundry/reports",
            Some(&s.lyra),
            None,
        )
        .await;
    assert_eq!(r.status, StatusCode::OK, "{}", r.body);
    assert_eq!(r.body["items"][0]["item"]["fid"], fid.as_str());
    let rid = r.body["items"][0]["reports"][0]["rid"]
        .as_str()
        .expect("rid")
        .to_owned();
    assert_eq!(r.body["items"][0]["reports"][0]["note"], "posted ten times");
    let a = s
        .send(
            Method::POST,
            &format!("/api/admin/foundry/reports/{rid}/dismiss"),
            Some(&s.lyra),
            None,
        )
        .await;
    assert_eq!(a.status, StatusCode::NO_CONTENT);
    let a = s
        .send(
            Method::POST,
            &format!("/api/admin/foundry/reports/{rid}/dismiss"),
            Some(&s.lyra),
            None,
        )
        .await;
    assert_eq!(
        (a.status, a.code()),
        (StatusCode::NOT_FOUND, "no_such_report")
    );
    let r = s
        .send(
            Method::GET,
            "/api/admin/foundry/reports",
            Some(&s.lyra),
            None,
        )
        .await;
    assert_eq!(r.body["items"], json!([]));
}

#[tokio::test]
async fn three_reports_hide_an_item_and_a_takedown_tells_the_owner_why() {
    let s = site();
    let id = s.save(&s.nova, "Fast duel", "Nova").await;
    let fid = s.share(&s.nova, &id).await;
    let copy = s
        .send(
            Method::POST,
            &format!("/api/foundry/{fid}/keep"),
            Some(&s.vega),
            None,
        )
        .await
        .body["id"]
        .as_str()
        .expect("copy")
        .to_owned();
    for who in [&s.vega, &s.orion, &s.lyra] {
        let a = s
            .send(
                Method::POST,
                &format!("/api/foundry/{fid}/report"),
                Some(who),
                Some(json!({"reason": "offensive"})),
            )
            .await;
        assert_eq!(a.status, StatusCode::ACCEPTED, "{}", a.body);
    }
    let list = s.send(Method::GET, "/api/foundry", None, None).await;
    assert_eq!(list.body["items"], json!([]), "hidden until staff look");
    let mine = s
        .send(
            Method::GET,
            &format!("/api/me/armory/{id}"),
            Some(&s.nova),
            None,
        )
        .await;
    assert_eq!(mine.body["shared"]["state"], "under_review");

    let takedown = format!("/api/admin/foundry/{fid}/takedown");
    let a = s
        .send(
            Method::POST,
            &takedown,
            Some(&s.lyra),
            Some(json!({"reason": " "})),
        )
        .await;
    assert_eq!(
        (a.status, a.code()),
        (StatusCode::UNPROCESSABLE_ENTITY, "invalid_report")
    );
    let a = s
        .send(
            Method::POST,
            &takedown,
            Some(&s.lyra),
            Some(json!({"reason": "An offensive name.", "remove_copies": true})),
        )
        .await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.body);
    assert_eq!(a.body["removed_copies"], 1);
    let mine = s
        .send(
            Method::GET,
            &format!("/api/me/armory/{id}"),
            Some(&s.nova),
            None,
        )
        .await;
    assert_eq!(mine.body["shared"]["state"], "taken_down");
    assert_eq!(mine.body["shared"]["reason"], "An offensive name.");
    let a = s
        .send(
            Method::POST,
            &format!("/api/me/armory/{id}/share"),
            Some(&s.nova),
            None,
        )
        .await;
    assert_eq!((a.status, a.code()), (StatusCode::CONFLICT, "taken_down"));
    let a = s
        .send(
            Method::GET,
            &format!("/api/me/armory/{copy}"),
            Some(&s.vega),
            None,
        )
        .await;
    assert_eq!(a.status, StatusCode::NOT_FOUND, "Vega's copy went with it");
    let r = s
        .send(
            Method::GET,
            "/api/admin/foundry/reports",
            Some(&s.lyra),
            None,
        )
        .await;
    assert_eq!(r.body["items"], json!([]), "its reports are closed");
}

#[tokio::test]
async fn the_listing_and_reports_are_rate_limited() {
    let s = site_with(|rl| {
        rl.with_limit(
            Scope::PublicFoundry,
            Limit {
                burst: 2,
                per_secs: 60,
            },
        )
        .with_limit(
            Scope::Report,
            Limit {
                burst: 1,
                per_secs: 3600,
            },
        )
    });
    for _ in 0..2 {
        assert_eq!(
            s.send(Method::GET, "/api/foundry", None, None).await.status,
            StatusCode::OK
        );
    }
    let a = s.send(Method::GET, "/api/foundry", None, None).await;
    assert_eq!(a.status, StatusCode::TOO_MANY_REQUESTS);

    let fid = s.share(&s.nova, &s.save(&s.nova, "a", "Nova").await).await;
    let fid2 = s.share(&s.nova, &s.save(&s.nova, "b", "Nova").await).await;
    let body = Some(json!({"reason": "spam"}));
    let a = s
        .send(
            Method::POST,
            &format!("/api/foundry/{fid}/report"),
            Some(&s.vega),
            body.clone(),
        )
        .await;
    assert_eq!(a.status, StatusCode::ACCEPTED);
    let a = s
        .send(
            Method::POST,
            &format!("/api/foundry/{fid2}/report"),
            Some(&s.vega),
            body,
        )
        .await;
    assert_eq!(a.status, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn the_listing_keeps_one_pilots_work_for_their_profile() {
    let s = site();
    let a = s.save(&s.nova, "Nova's mode", "Nova").await;
    s.share(&s.nova, &a).await;
    let b = s.save(&s.vega, "Vega's mode", "Vega").await;
    s.share(&s.vega, &b).await;
    let names = |body: &Value| -> Vec<String> {
        body["items"]
            .as_array()
            .expect("items")
            .iter()
            .map(|i| i["made_by"].as_str().expect("made_by").to_owned())
            .collect()
    };
    let all = s.send(Method::GET, "/api/foundry", None, None).await;
    let mut both = names(&all.body);
    both.sort();
    assert_eq!(both, ["Nova", "Vega"]);
    for q in [
        "made_by=nova",
        "made_by=%20Nova%20",
        "kind=mode&made_by=NOVA",
    ] {
        let a = s
            .send(Method::GET, &format!("/api/foundry?{q}"), None, None)
            .await;
        assert_eq!(a.status, StatusCode::OK, "{q}: {}", a.body);
        assert_eq!(names(&a.body), ["Nova"], "{q}");
    }
    let none = s
        .send(Method::GET, "/api/foundry?made_by=Orion", None, None)
        .await;
    assert_eq!(none.body["items"], json!([]));
    for bad in [
        "made_by=",
        "made_by=%20%20%20",
        "made_by=ab",
        "made_by=twenty%20characters%20xx",
        "made_by=a%0Ab%0Ac",
    ] {
        let a = s
            .send(Method::GET, &format!("/api/foundry?{bad}"), None, None)
            .await;
        assert_eq!(a.status, StatusCode::BAD_REQUEST, "{bad}");
    }
}

#[tokio::test]
async fn the_listing_searches_words_and_sorts_by_most_kept() {
    let s = site();
    let a = s.save(&s.nova, "Lava vs Ice", "Nova").await;
    let lava = s.share(&s.nova, &a).await;
    let b = s.save(&s.vega, "Ice-cold duel", "Vega").await;
    let ice = s.share(&s.vega, &b).await;
    let c = s.save(&s.vega, "Slow_duel", "Vega").await;
    let slow = s.share(&s.vega, &c).await;
    async fn set(s: &Site, q: &str) -> Vec<String> {
        let mut v = ids(s, q).await;
        v.sort();
        v
    }
    let sorted = |mut v: Vec<String>| {
        v.sort();
        v
    };
    async fn ids(s: &Site, q: &str) -> Vec<String> {
        let a = s
            .send(Method::GET, &format!("/api/foundry?{q}"), None, None)
            .await;
        assert_eq!(a.status, StatusCode::OK, "{q}: {}", a.body);
        a.body["items"]
            .as_array()
            .expect("items")
            .iter()
            .map(|i| i["fid"].as_str().expect("fid").to_owned())
            .collect()
    }
    // every word starts a word of the name or the maker, in any case; punctuation parts words
    assert_eq!(
        set(&s, "q=ice").await,
        sorted(vec![ice.clone(), lava.clone()])
    );
    assert_eq!(set(&s, "q=ICE%20lav").await, sorted(vec![lava.clone()]));
    assert_eq!(set(&s, "q=cold").await, sorted(vec![ice.clone()]));
    assert_eq!(
        set(&s, "q=duel").await,
        sorted(vec![slow.clone(), ice.clone()])
    );
    assert_eq!(
        set(&s, "q=vega%20duel").await,
        sorted(vec![slow.clone(), ice.clone()]),
        "the maker's name too"
    );
    assert!(
        ids(&s, "q=ce").await.is_empty(),
        "a word's start, not its middle"
    );
    // % and _ are between words, never wildcards
    assert_eq!(set(&s, "q=slow_duel").await, sorted(vec![slow.clone()]));
    assert!(ids(&s, "q=%25").await.len() == 3, "no words: everything");
    assert!(ids(&s, "q=s%25l").await.is_empty());
    assert_eq!(
        set(&s, "q=ice&made_by=vega").await,
        sorted(vec![ice.clone()]),
        "with the other filters"
    );
    // most kept first, then newest
    assert_eq!(ids(&s, "sort=new").await, ids(&s, "").await, "the default");
    // keep the items newest-first lists last, so most kept first is another order: the
    // last twice, the middle once (Orion and Lyra shared none of them)
    let new = ids(&s, "sort=new").await;
    for (who, fid) in [(&s.orion, &new[2]), (&s.lyra, &new[2]), (&s.orion, &new[1])] {
        let k = s
            .send(
                Method::POST,
                &format!("/api/foundry/{fid}/keep"),
                Some(who),
                None,
            )
            .await;
        assert_eq!(k.status, StatusCode::CREATED, "{}", k.body);
    }
    let kept = vec![new[2].clone(), new[1].clone(), new[0].clone()];
    assert_eq!(ids(&s, "sort=kept").await, kept);
    assert_eq!(ids(&s, "sort=new").await, new, "newest first is unchanged");
    let duels: Vec<String> = kept.iter().filter(|f| **f != lava).cloned().collect();
    assert_eq!(ids(&s, "sort=kept&q=duel").await, duels, "with the search");
    let many = (1..=9)
        .map(|i| format!("w{i}"))
        .collect::<Vec<_>>()
        .join("%20");
    let long = "x".repeat(33);
    for bad in [
        "sort=old".to_owned(),
        "sort=KEPT".to_owned(),
        format!("q={many}"),
        format!("q={long}"),
        format!("q={}", "a%20".repeat(101)),
    ] {
        let a = s
            .send(Method::GET, &format!("/api/foundry?{bad}"), None, None)
            .await;
        assert_eq!(a.status, StatusCode::BAD_REQUEST, "{bad}");
    }
    let a = s
        .send(Method::GET, "/api/foundry?sort=old", None, None)
        .await;
    assert_eq!(a.body["error"]["message"], "A sort is new or kept.");
    let a = s
        .send(Method::GET, &format!("/api/foundry?q={long}"), None, None)
        .await;
    assert_eq!(
        a.body["error"]["message"],
        "A search is at most 8 words of up to 32 letters or digits each."
    );
    // 8 words, repeated ones once, are fine
    assert_eq!(
        ids(&s, &format!("q={}", vec!["duel"; 20].join("%20")))
            .await
            .len(),
        2
    );
}

#[tokio::test]
async fn the_pilots_list_names_who_shared_with_counts_and_nothing_else() {
    let s = site();
    let empty = s.send(Method::GET, "/api/foundry/pilots", None, None).await;
    assert_eq!(empty.status, StatusCode::OK);
    assert_eq!(empty.body, json!({"pilots": []}));
    for (who, name, by) in [
        (&s.vega, "a", "Vega"),
        (&s.nova, "b", "Nova"),
        (&s.vega, "c", "Vega"),
    ] {
        s.share(who, &s.save(who, name, by).await).await;
    }
    let hidden = s
        .share(&s.orion, &s.save(&s.orion, "d", "Orion").await)
        .await;
    let gone = s.save(&s.lyra, "e", "Lyra").await;
    s.share(&s.lyra, &gone).await;
    s.send(
        Method::DELETE,
        &format!("/api/me/armory/{gone}/share"),
        Some(&s.lyra),
        None,
    )
    .await;
    let t = s
        .send(
            Method::POST,
            &format!("/api/admin/foundry/{hidden}/takedown"),
            Some(&s.lyra),
            Some(json!({"reason": "Copied."})),
        )
        .await;
    assert_eq!(t.status, StatusCode::OK, "{}", t.body);
    let a = s
        .send(Method::GET, "/api/foundry/pilots", Some(&s.nova), None)
        .await;
    assert_eq!(a.status, StatusCode::OK);
    assert_eq!(
        a.body,
        json!({"pilots": [{"name": "Nova", "count": 1}, {"name": "Vega", "count": 2}]}),
        "A to Z, taken-down and unshared items left out, and only names and counts"
    );
    // a name's count is what ?made_by= lists for it
    let v = s
        .send(Method::GET, "/api/foundry?made_by=Vega", None, None)
        .await;
    assert_eq!(v.body["items"].as_array().expect("items").len(), 2);
}

#[tokio::test]
async fn the_pilots_list_is_rate_limited_with_the_listing() {
    let s = site_with(|rl| {
        rl.with_limit(
            Scope::PublicFoundry,
            Limit {
                burst: 1,
                per_secs: 60,
            },
        )
    });
    assert_eq!(
        s.send(Method::GET, "/api/foundry/pilots", None, None)
            .await
            .status,
        StatusCode::OK
    );
    assert_eq!(
        s.send(Method::GET, "/api/foundry", None, None).await.status,
        StatusCode::TOO_MANY_REQUESTS
    );
    assert_eq!(
        s.send(Method::GET, "/api/foundry/pilots", None, None)
            .await
            .status,
        StatusCode::TOO_MANY_REQUESTS
    );
}
