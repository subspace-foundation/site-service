//! Wearing Armory items over HTTP: slots (ships 1 to 8, each kind for every ship or, for the
//! kinds a ship's shots wear, per ship), sets and their apply plan, and single icons of the HUD
//! icons sheet worn over it. Removing an item clears its slots, set place and worn icons.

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
use site_service::ratelimit::RateLimiter;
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
    nova: String,
    vega: String,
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
    fn message(&self) -> String {
        self.json()["error"]["message"]
            .as_str()
            .unwrap_or("")
            .to_owned()
    }
}

fn site(max: i64) -> Site {
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("site-armory-slots-{}-{n}", std::process::id()));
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
    let nova = accounts
        .sign_up_without_email("Nova", "correct horse")
        .expect("nova")
        .token;
    let vega = accounts
        .sign_up_without_email("Vega", "battery staple")
        .expect("vega")
        .token;
    let up = Uploads::new(dir.join("uploads"), &format!("{BASE}/"), max).expect("uploads");
    let state = AppState::new(
        accounts,
        RateLimiter::new(clock.clone()),
        clock.clone(),
        ORIGIN,
        false,
        true,
    )
    .with_uploads(Arc::new(up));
    Site {
        dir,
        app: router(state.clone()),
        nova,
        vega,
    }
}

impl Site {
    async fn send(
        &self,
        method: Method,
        path: &str,
        who: Option<&str>,
        host: Option<&str>,
        body: Vec<u8>,
    ) -> Answer {
        let mut b = Request::builder()
            .method(method)
            .uri(path)
            .header(header::ORIGIN, ORIGIN);
        if let Some(s) = who {
            b = b.header(header::COOKIE, format!("{COOKIE}={s}"));
        }
        if let Some(h) = host {
            b = b.header(header::HOST, h);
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
        let bytes = res
            .into_body()
            .collect()
            .await
            .expect("body")
            .to_bytes()
            .to_vec();
        Answer { status, bytes }
    }

    async fn put(&self, who: &str, query: &str, body: Vec<u8>) -> Answer {
        self.send(
            Method::POST,
            &format!("/api/me/armory/files?{query}"),
            Some(who),
            None,
            body,
        )
        .await
    }
}

fn png(w: u32, h: u32) -> Vec<u8> {
    let mut b = b"\x89PNG\r\n\x1a\n".to_vec();
    b.extend_from_slice(&13u32.to_be_bytes());
    b.extend_from_slice(b"IHDR");
    b.extend_from_slice(&w.to_be_bytes());
    b.extend_from_slice(&h.to_be_bytes());
    b.extend_from_slice(&[8, 6, 0, 0, 0, 0, 0, 0, 0]);
    b
}

impl Site {
    async fn json(&self, method: Method, path: &str, who: &str, body: Value) -> Answer {
        let bytes = if body.is_null() {
            Vec::new()
        } else {
            serde_json::to_vec(&body).expect("json")
        };
        self.send(method, path, Some(who), None, bytes).await
    }

    /// Keeps a graphic of `sheet` for `who`, named `name`, and returns its id. `fill` makes the
    /// bytes differ, so each is its own file.
    async fn graphic(&self, who: &str, sheet: &str, (w, h): (u32, u32), name: &str) -> String {
        let a = self
            .put(
                who,
                &format!(
                    "kind=graphic&sheet={sheet}&name={name}&made_by={}",
                    if who == self.nova { "Nova" } else { "Vega" }
                ),
                png(w, h),
            )
            .await;
        assert_eq!(a.status, StatusCode::CREATED, "{sheet}: {}", a.message());
        a.json()["id"].as_str().expect("id").to_owned()
    }

    async fn slot(&self, who: &str, slot: &str, ship: i64, item: Option<&str>) -> Answer {
        self.json(
            Method::PUT,
            "/api/me/armory/slots",
            who,
            json!({ "slot": slot, "ship": ship, "item": item }),
        )
        .await
    }

    async fn wearing(&self, who: &str) -> Value {
        let a = self
            .json(Method::GET, "/api/me/armory/slots", who, Value::Null)
            .await;
        assert_eq!(a.status, StatusCode::OK, "{}", a.message());
        a.json()
    }

    async fn new_set(&self, who: &str, name: &str) -> String {
        let a = self
            .json(
                Method::POST,
                "/api/me/armory/sets",
                who,
                json!({ "name": name }),
            )
            .await;
        assert_eq!(a.status, StatusCode::CREATED, "{}", a.message());
        a.json()["id"].as_str().expect("id").to_owned()
    }

    async fn put_in(&self, who: &str, set: &str, item: &str, put: bool) -> Answer {
        self.json(
            Method::PUT,
            &format!("/api/me/armory/sets/{set}/items"),
            who,
            json!({ "item": item, "in": put }),
        )
        .await
    }

    async fn apply(&self, who: &str, set: &str, body: Value) -> Answer {
        self.json(
            Method::POST,
            &format!("/api/me/armory/sets/{set}/apply"),
            who,
            body,
        )
        .await
    }

    async fn cells(&self, who: &str, item: &str, cells: Value) -> Answer {
        self.json(
            Method::PUT,
            &format!("/api/me/armory/{item}/cells"),
            who,
            json!({ "cells": cells }),
        )
        .await
    }
}

/// The item on `slot` for `ship`, if any.
fn on(w: &Value, slot: &str, ship: i64) -> Option<String> {
    w["slots"].as_array().expect("slots").iter().find_map(|s| {
        (s["slot"] == slot && s["ship"] == ship)
            .then(|| s["item"].as_str().expect("item").to_owned())
    })
}

fn patches(w: &Value) -> Vec<String> {
    w["patches"]
        .as_array()
        .expect("patches")
        .iter()
        .map(|p| p["item"].as_str().expect("item").to_owned())
        .collect()
}

/// A three-tile map.
fn map_bytes() -> Vec<u8> {
    (0..3u32)
        .flat_map(|i| (i | (1 << 24)).to_le_bytes())
        .collect()
}

const SHIP: (u32, u32) = (360, 144);
const BULLETS: (u32, u32) = (20, 50);
const BOMBS: (u32, u32) = (160, 208);
const SHIELD: (u32, u32) = (160, 16);
const ICONS: (u32, u32) = (234, 144);

#[tokio::test]
async fn slots_need_a_session_and_start_empty() {
    let s = site(uploads::SITE_MAX);
    let a = s
        .send(Method::GET, "/api/me/armory/slots", None, None, Vec::new())
        .await;
    assert_eq!(a.status, StatusCode::UNAUTHORIZED);
    let w = s.wearing(&s.nova).await;
    assert_eq!(w["slots"], json!([]));
    assert_eq!(w["patches"], json!([]));
    assert_eq!(
        w["rules"]["per_ship"],
        json!(["bullets", "bombs", "mines", "shrapnel"])
    );
}

#[tokio::test]
async fn each_slot_takes_only_what_goes_there() {
    let s = site(uploads::SITE_MAX);
    let warbird = s.graphic(&s.nova, "ship1", SHIP, "Warbird").await;
    let coins = s.graphic(&s.nova, "bullets", BULLETS, "Coins").await;
    let bags = s.graphic(&s.nova, "bombs", BOMBS, "Bags").await;
    let shield = s.graphic(&s.nova, "shield", SHIELD, "Glow").await;

    // a ship sheet goes on any ship (all eight are the same layout), never on "every ship"
    assert_eq!(
        s.slot(&s.nova, "ship", 3, Some(&warbird)).await.status,
        StatusCode::OK
    );
    let a = s.slot(&s.nova, "ship", 0, Some(&warbird)).await;
    assert_eq!(a.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(a.message(), "Choose a ship from 1 to 8.");
    // a ship's shots: every ship, and one ship over it
    assert_eq!(
        s.slot(&s.nova, "bullets", 0, Some(&coins)).await.status,
        StatusCode::OK
    );
    let w = s.slot(&s.nova, "bullets", 5, Some(&coins)).await;
    assert_eq!(w.status, StatusCode::OK);
    let w = w.json();
    assert_eq!(on(&w, "ship", 3).as_deref(), Some(warbird.as_str()));
    assert_eq!(on(&w, "bullets", 0).as_deref(), Some(coins.as_str()));
    assert_eq!(on(&w, "bullets", 5).as_deref(), Some(coins.as_str()));
    // the wrong sheet for a slot is refused
    let a = s.slot(&s.nova, "bullets", 0, Some(&bags)).await;
    assert_eq!(a.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(a.code(), "invalid_item");
    assert_eq!(a.message(), "Bags goes on bombs, not on bullets.");
    assert_eq!(
        s.slot(&s.nova, "ship", 2, Some(&coins)).await.message(),
        "Coins goes on bullets, not on ship."
    );
    // shared kinds look the same for every ship
    let a = s.slot(&s.nova, "shield", 2, Some(&shield)).await;
    assert_eq!(a.message(), "shield looks the same for every ship.");
    assert_eq!(
        s.slot(&s.nova, "shield", 0, Some(&shield)).await.status,
        StatusCode::OK
    );
    // names that are not slots
    for slot in ["ships", "ship1", "lasers", ""] {
        let a = s.slot(&s.nova, slot, 0, None).await;
        assert_eq!(a.status, StatusCode::UNPROCESSABLE_ENTITY, "{slot}");
    }
    // the sheet of all eight ships and other kinds aren't worn
    let all = s.graphic(&s.nova, "ships", (360, 1152), "All").await;
    assert!(
        s.slot(&s.nova, "ship", 1, Some(&all))
            .await
            .message()
            .contains("isn't worn")
    );
    // another account's item is not found
    let theirs = s.graphic(&s.vega, "bullets", BULLETS, "Theirs").await;
    let a = s.slot(&s.nova, "bullets", 0, Some(&theirs)).await;
    assert_eq!(a.status, StatusCode::NOT_FOUND);
    assert_eq!(a.code(), "no_such_item");
    // emptying a slot
    let w = s.slot(&s.nova, "bullets", 5, None).await.json();
    assert_eq!(on(&w, "bullets", 5), None);
    assert_eq!(on(&w, "bullets", 0).as_deref(), Some(coins.as_str()));
    // nothing of Nova's shows for Vega
    assert_eq!(s.wearing(&s.vega).await["slots"], json!([]));
}

#[tokio::test]
async fn sets_are_made_renamed_filled_and_removed() {
    let s = site(uploads::SITE_MAX);
    let coins = s.graphic(&s.nova, "bullets", BULLETS, "Coins").await;
    let money = s.new_set(&s.nova, " Money ").await;
    let other = s.new_set(&s.nova, "Other").await;
    let a = s
        .json(
            Method::POST,
            "/api/me/armory/sets",
            &s.nova,
            json!({ "name": "  " }),
        )
        .await;
    assert_eq!(a.message(), "Give the set a name.");
    let a = s
        .json(
            Method::PATCH,
            &format!("/api/me/armory/sets/{money}"),
            &s.nova,
            json!({ "name": "Cash" }),
        )
        .await;
    assert_eq!(a.json()["name"], "Cash");
    // an item is in one set at a time
    assert_eq!(
        s.put_in(&s.nova, &money, &coins, true).await.json()["items"],
        json!([coins])
    );
    assert_eq!(
        s.put_in(&s.nova, &other, &coins, true).await.json()["items"],
        json!([coins])
    );
    let sets = s
        .json(Method::GET, "/api/me/armory/sets", &s.nova, Value::Null)
        .await
        .json();
    assert_eq!(sets["sets"][0]["name"], "Cash");
    assert_eq!(sets["sets"][0]["items"], json!([]));
    assert_eq!(sets["sets"][1]["items"], json!([coins]));
    assert_eq!(
        s.put_in(&s.nova, &money, &coins, false).await.message(),
        "That isn't in this set."
    );
    assert_eq!(
        s.put_in(&s.nova, &other, &coins, false).await.json()["items"],
        json!([])
    );
    // another account's set or item is not found
    let a = s.put_in(&s.vega, &money, &coins, true).await;
    assert_eq!(
        (a.status, a.code().as_str()),
        (StatusCode::NOT_FOUND, "no_such_set")
    );
    let theirs = s.new_set(&s.vega, "Theirs").await;
    let a = s.put_in(&s.vega, &theirs, &coins, true).await;
    assert_eq!(a.code(), "no_such_item");
    // removing a set keeps its items
    s.put_in(&s.nova, &money, &coins, true).await;
    let a = s
        .json(
            Method::DELETE,
            &format!("/api/me/armory/sets/{money}"),
            &s.nova,
            Value::Null,
        )
        .await;
    assert_eq!(a.status, StatusCode::NO_CONTENT);
    let a = s
        .json(
            Method::GET,
            &format!("/api/me/armory/{coins}"),
            &s.nova,
            Value::Null,
        )
        .await;
    assert_eq!(a.status, StatusCode::OK);
    let a = s
        .json(
            Method::DELETE,
            &format!("/api/me/armory/sets/{money}"),
            &s.nova,
            Value::Null,
        )
        .await;
    assert_eq!(a.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn applying_a_set_plans_first_and_wears_each_on_its_place() {
    let s = site(uploads::SITE_MAX);
    let coins = s.graphic(&s.nova, "bullets", BULLETS, "Coins").await;
    let pennies = s.graphic(&s.nova, "bullets", BULLETS, "Pennies").await;
    let bags = s.graphic(&s.nova, "bombs", BOMBS, "Bags").await;
    let vault = s.graphic(&s.nova, "ship2", SHIP, "Vault").await;
    let safe = s.graphic(&s.nova, "ship5", SHIP, "Safe").await;
    let old = s.graphic(&s.nova, "bombs", BOMBS, "Old").await;
    let map = s
        .put(&s.nova, "kind=map&name=Arena&made_by=Nova", map_bytes())
        .await;
    let map = map.json()["id"].as_str().expect("map id").to_owned();
    s.slot(&s.nova, "bombs", 0, Some(&old)).await;
    let set = s.new_set(&s.nova, "Money").await;
    for i in [&coins, &vault, &pennies, &bags, &safe, &map] {
        assert_eq!(
            s.put_in(&s.nova, &set, i, true).await.status,
            StatusCode::OK
        );
    }

    // a preview changes nothing
    let p = s.apply(&s.nova, &set, json!({ "preview": true })).await;
    assert_eq!(p.status, StatusCode::OK, "{}", p.message());
    let p = p.json();
    assert_eq!(p["applied"], false);
    let steps: Vec<(String, String, i64)> = p["steps"]
        .as_array()
        .expect("steps")
        .iter()
        .map(|s| {
            (
                s["name"].as_str().unwrap().to_owned(),
                s["slot"].as_str().unwrap().to_owned(),
                s["ship"].as_i64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        steps,
        [
            ("Coins".into(), "bullets".into(), 0),
            ("Vault".into(), "ship".into(), 1),
            ("Bags".into(), "bombs".into(), 0),
            ("Safe".into(), "ship".into(), 2),
        ],
        "ships go on 1, 2... in set order"
    );
    assert_eq!(p["steps"][2]["replaces"], json!([old]));
    let skipped: Vec<&str> = p["skipped"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["why"].as_str().unwrap())
        .collect();
    assert_eq!(skipped, ["Coins is the set's bullets", "A map isn't worn."]);
    assert_eq!(
        on(&s.wearing(&s.nova).await, "bombs", 0).as_deref(),
        Some(old.as_str())
    );

    // two ships on one ship is refused before anything changes
    let a = s
        .apply(&s.nova, &set, json!({ "ships": { &vault: 4, &safe: 4 } }))
        .await;
    assert_eq!(a.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        a.message(),
        "Vault and Safe are both on the Leviathan. Pick another ship for one of them."
    );
    assert_eq!(
        on(&s.wearing(&s.nova).await, "bombs", 0).as_deref(),
        Some(old.as_str())
    );

    // applied: Safe left out, Vault on ship 7
    let p = s
        .apply(&s.nova, &set, json!({ "ships": { &vault: 7, &safe: 0 } }))
        .await
        .json();
    assert_eq!(p["applied"], true);
    let w = s.wearing(&s.nova).await;
    assert_eq!(on(&w, "bullets", 0).as_deref(), Some(coins.as_str()));
    assert_eq!(on(&w, "bombs", 0).as_deref(), Some(bags.as_str()));
    assert_eq!(on(&w, "ship", 7).as_deref(), Some(vault.as_str()));
    assert_eq!(on(&w, "ship", 2), None);
    // applied again: everything is already on
    let p = s
        .apply(&s.nova, &set, json!({ "ships": { &vault: 7, &safe: 0 } }))
        .await
        .json();
    assert!(
        p["steps"]
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["same"] == true)
    );
    let a = s.apply(&s.vega, &set, json!({})).await;
    assert_eq!(a.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn single_icons_hold_cells_of_the_icons_sheet_and_go_over_it() {
    let s = site(uploads::SITE_MAX);
    let gold = s.graphic(&s.nova, "icons", ICONS, "Gold").await;
    let silver = s.graphic(&s.nova, "icons", ICONS, "Silver").await;
    let whole = s.graphic(&s.nova, "icons", ICONS, "Whole").await;
    let coins = s.graphic(&s.nova, "bullets", BULLETS, "Coins").await;

    // the cells are checked against the sheet's 54
    let a = s.cells(&s.nova, &gold, json!([54])).await;
    assert_eq!(a.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        a.message(),
        "That isn't one of the sheet's cells: they are 0 to 53."
    );
    assert_eq!(
        s.cells(&s.nova, &gold, json!([])).await.message(),
        "Choose at least one icon."
    );
    assert!(
        s.cells(&s.nova, &coins, json!([1]))
            .await
            .message()
            .starts_with("Only an item of the HUD icons sheet")
    );
    assert_eq!(
        s.cells(&s.nova, &gold, json!(-1)).await.status,
        StatusCode::BAD_REQUEST
    );
    let w = s.cells(&s.nova, &gold, json!([23, 13, 13])).await.json();
    assert_eq!(w["cells"][&gold], json!([13, 23]));
    s.cells(&s.nova, &silver, json!([23, 30])).await;
    // every cell is the whole sheet again
    let all: Vec<u16> = (0..54).collect();
    let w = s.cells(&s.nova, &whole, json!(all)).await.json();
    assert!(w["cells"].get(&whole).is_none());

    // a single icon isn't put on a slot, and a whole sheet isn't worn over it
    assert!(
        s.slot(&s.nova, "icons", 0, Some(&gold))
            .await
            .message()
            .contains("holds single icons")
    );
    assert_eq!(
        s.slot(&s.nova, "icons", 0, Some(&whole)).await.status,
        StatusCode::OK
    );
    let a = s
        .json(
            Method::POST,
            &format!("/api/me/armory/{whole}/wear"),
            &s.nova,
            Value::Null,
        )
        .await;
    assert_eq!(
        a.message(),
        "Whole is a whole sheet: put it on its slot instead."
    );

    // wearing one takes off a worn one holding one of its cells
    let w = s
        .json(
            Method::POST,
            &format!("/api/me/armory/{gold}/wear"),
            &s.nova,
            Value::Null,
        )
        .await
        .json();
    assert_eq!(patches(&w), [gold.as_str()]);
    assert_eq!(w["patches"][0]["cells"], json!([13, 23]));
    let w = s
        .json(
            Method::POST,
            &format!("/api/me/armory/{silver}/wear"),
            &s.nova,
            Value::Null,
        )
        .await
        .json();
    assert_eq!(patches(&w), [silver.as_str()], "they share cell 23");
    let a = s
        .json(
            Method::POST,
            &format!("/api/me/armory/{gold}/off"),
            &s.nova,
            Value::Null,
        )
        .await;
    assert_eq!(a.message(), "You aren't wearing that.");
    let w = s
        .json(
            Method::POST,
            &format!("/api/me/armory/{silver}/off"),
            &s.nova,
            Value::Null,
        )
        .await
        .json();
    assert_eq!(patches(&w), Vec::<String>::new());

    // in a set: whole sheets first, then single icons over them; the first holding a cell wins
    let set = s.new_set(&s.nova, "Shiny").await;
    for i in [&gold, &silver, &coins] {
        s.put_in(&s.nova, &set, i, true).await;
    }
    let p = s.apply(&s.nova, &set, json!({})).await.json();
    let order: Vec<&str> = p["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert_eq!(order, ["Coins", "Gold"]);
    assert_eq!(p["steps"][1]["over"], true);
    assert_eq!(p["skipped"][0]["why"], "Gold is the set's icons there");
    assert_eq!(patches(&s.wearing(&s.nova).await), [gold.as_str()]);
}

#[tokio::test]
async fn removing_an_item_clears_its_slots_set_place_and_worn_icons() {
    let s = site(uploads::SITE_MAX);
    let coins = s.graphic(&s.nova, "bullets", BULLETS, "Coins").await;
    let gold = s.graphic(&s.nova, "icons", ICONS, "Gold").await;
    s.slot(&s.nova, "bullets", 0, Some(&coins)).await;
    s.slot(&s.nova, "bullets", 4, Some(&coins)).await;
    s.cells(&s.nova, &gold, json!([3])).await;
    s.json(
        Method::POST,
        &format!("/api/me/armory/{gold}/wear"),
        &s.nova,
        Value::Null,
    )
    .await;
    let set = s.new_set(&s.nova, "Money").await;
    s.put_in(&s.nova, &set, &coins, true).await;
    s.put_in(&s.nova, &set, &gold, true).await;
    for id in [&coins, &gold] {
        let a = s
            .json(
                Method::DELETE,
                &format!("/api/me/armory/{id}"),
                &s.nova,
                Value::Null,
            )
            .await;
        assert!(a.status.is_success(), "{}", a.message());
    }
    let w = s.wearing(&s.nova).await;
    assert_eq!(w["slots"], json!([]));
    assert_eq!(w["patches"], json!([]));
    assert_eq!(w["cells"], json!({}));
    let sets = s
        .json(Method::GET, "/api/me/armory/sets", &s.nova, Value::Null)
        .await
        .json();
    assert_eq!(sets["sets"][0]["items"], json!([]));
}
