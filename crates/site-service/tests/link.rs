//! The zone link end to end: a zone dials the real server over a WebSocket, an account links it
//! with a claim code, sees it in "My zones", and reads from it through a relayed request.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, StatusCode, header};
use futures_util::{SinkExt, StreamExt};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use site_accounts::{Accounts, ManualClock, MemoryMailer, mail};
use site_link::proto::{self, Claim, Frame, Software};
use site_link::{Link, LinkKey};
use site_service::features::Catalogue;
use site_service::ratelimit::{Limit, RateLimiter, Scope};
use site_service::{AppState, router};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::{self, Message};
use tower::ServiceExt;

const ORIGIN: &str = "https://example.org";
const COOKIE: &str = "__Host-fsid";

struct Site {
    dir: PathBuf,
    app: Router,
    addr: SocketAddr,
    session: String,
    /// A second account's session, with no zone of its own.
    other: String,
    clock: Arc<ManualClock>,
}

impl Drop for Site {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn site(tag: &str, with_link: bool) -> Site {
    site_with(tag, with_link, None).await
}

/// A site whose feature catalogue is `features` (written to `features.json`), feature ops limited
/// to `feature_ops` per account and zone.
async fn site_with(tag: &str, with_link: bool, features: Option<(Value, u32)>) -> Site {
    let dir = std::env::temp_dir().join(format!("site-service-link-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    let path = dir.join("site.db");
    let clock = Arc::new(ManualClock::at(1_800_000_000));
    let mail = Arc::new(MemoryMailer::new());
    let accounts = Accounts::open(&path, ORIGIN, clock.clone(), mail.clone()).expect("open");
    accounts
        .sign_up("Nova", "nova@example.org", "correct horse")
        .expect("sign up");
    let t = mail
        .last_token("nova@example.org", mail::CONFIRM_PATH)
        .expect("link");
    let session = accounts.verify_email(&t).expect("verify").token;
    let other = accounts
        .sign_up_without_email("Vega", "battery staple")
        .expect("sign up")
        .token;
    let mut limits = RateLimiter::new(clock.clone());
    if let Some((_, n)) = &features {
        limits = limits.with_limit(
            Scope::FeatureOps,
            Limit {
                burst: *n,
                per_secs: 3600,
            },
        );
    }
    let mut state = AppState::new(accounts, limits, clock.clone(), ORIGIN, false, true);
    if with_link {
        let link = Link::open(&path, LinkKey::from_bytes([3; 32]), clock.clone()).expect("link");
        state = state.with_link(Arc::new(link));
    }
    if let Some((list, _)) = &features {
        let file = dir.join("features.json");
        std::fs::write(&file, list.to_string()).expect("write");
        state = state.with_catalogue(Arc::new(Catalogue::new(file)));
    }
    let app = router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let served = app.clone();
    tokio::spawn(async move {
        axum::serve(
            listener,
            served.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
    });
    Site {
        dir,
        app,
        addr,
        session,
        other,
        clock,
    }
}

impl Site {
    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        self.call_as(&self.session, method, path, body).await
    }

    async fn call_as(
        &self,
        session: &str,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut b = Request::builder()
            .method(method)
            .uri(path)
            .header(header::ORIGIN, ORIGIN)
            .header(header::COOKIE, format!("{COOKIE}={session}"));
        let mut req = match body {
            Some(v) => {
                b = b.header(header::CONTENT_TYPE, "application/json");
                b.body(Body::from(v.to_string()))
            }
            None => b.body(Body::empty()),
        }
        .expect("request");
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40000))));
        let res = self.app.clone().oneshot(req).await.expect("response");
        let status = res.status();
        let bytes = res.into_body().collect().await.expect("body").to_bytes();
        let v = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        (status, v)
    }

    /// A POST with the given headers (and no Origin unless given); the status, content type and
    /// body text.
    async fn post_raw(
        &self,
        path: &str,
        body: Value,
        headers: &[(&str, &str)],
    ) -> (StatusCode, String, String) {
        let mut b = Request::builder()
            .method(Method::POST)
            .uri(path)
            .header(header::COOKIE, format!("{COOKIE}={}", self.session))
            .header(header::CONTENT_TYPE, "application/json");
        for (k, v) in headers {
            b = b.header(*k, *v);
        }
        let mut req = b.body(Body::from(body.to_string())).expect("request");
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40000))));
        let res = self.app.clone().oneshot(req).await.expect("response");
        let status = res.status();
        let ty = res
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        let bytes = res.into_body().collect().await.expect("body").to_bytes();
        (status, ty, String::from_utf8_lossy(&bytes).into_owned())
    }

    /// Links a zone that offers the feature ops; its socket and zone id.
    async fn linked_zone(&self) -> (Ws, String) {
        let (_, code) = self
            .call(
                Method::POST,
                "/api/me/link-codes",
                Some(json!({"kind": "claim"})),
            )
            .await;
        let mut ws = self.dial(true).await.expect("dial");
        let hello = Frame::Hello {
            protocol: 1,
            software: Software {
                name: "test-zone".into(),
                version: "1.0.0".into(),
            },
            ops: site_link::READ_OPS
                .iter()
                .chain(site_link::FEATURE_OPS)
                .map(|o| o.to_string())
                .collect(),
            scopes: vec!["read".into(), "features".into()],
            zone_id: None,
            claim: Some(Claim {
                code: proto::normalize_code(code["code"].as_str().expect("code")).expect("code"),
                name: Some("Nova".into()),
            }),
        };
        ws.send(Message::Text(hello.to_text().into()))
            .await
            .expect("send");
        let Frame::Welcome { zone_id, .. } = next_frame(&mut ws).await else {
            panic!("welcome");
        };
        (ws, zone_id)
    }

    async fn dial(
        &self,
        subprotocol: bool,
    ) -> Result<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        tungstenite::Error,
    > {
        let mut req = format!("ws://{}/link/v1", self.addr)
            .into_client_request()
            .expect("request");
        if subprotocol {
            req.headers_mut().insert(
                header::SEC_WEBSOCKET_PROTOCOL,
                proto::SUBPROTOCOL.parse().expect("header"),
            );
        }
        let (ws, res) = tokio_tungstenite::connect_async(req).await?;
        assert_eq!(
            res.headers()
                .get(header::SEC_WEBSOCKET_PROTOCOL)
                .and_then(|v| v.to_str().ok()),
            Some(proto::SUBPROTOCOL),
            "the site chooses the subprotocol"
        );
        Ok(ws)
    }
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn send(ws: &mut Ws, f: Frame) {
    ws.send(Message::Text(f.to_text().into()))
        .await
        .expect("send");
}

fn ok(v: Value) -> Option<serde_json::Map<String, Value>> {
    v.as_object().cloned()
}

/// The events of a server-sent event stream, as (event, data).
fn events(text: &str) -> Vec<(String, Value)> {
    text.split("\n\n")
        .filter(|b| !b.trim().is_empty())
        .map(|b| {
            let mut ev = String::new();
            let mut data = String::new();
            for line in b.lines() {
                if let Some(e) = line.strip_prefix("event:") {
                    ev = e.trim().to_owned();
                } else if let Some(d) = line.strip_prefix("data:") {
                    data.push_str(d.trim_start());
                }
            }
            (ev, serde_json::from_str(&data).expect("event data"))
        })
        .collect()
}

const SHA: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn catalogue() -> Value {
    json!({"format": 1, "features": [
        {
            "id": "example.round-mode", "version": "0.2.0", "name": "Round mode",
            "url": "https://example.org/features/files/example.round-mode-0.2.0.feature.zip",
            "sha256": SHA, "signature": "feature-bundle-signature 1\nkey 00\nsig 00\n",
            "module": {"id": "round_mode", "api": "0.4.0"},
            "requires": {"server_api": ">=0.4, <1", "server": ["ledger>=1"]},
            "uses": {"scope": ["zone", "arena"]},
        },
        {
            "id": "example.shop", "version": "1.0.0", "name": "Shop",
            "url": "https://example.org/features/files/example.shop-1.0.0.feature.zip",
            "sha256": SHA, "signature": "feature-bundle-signature 1\n",
            "module": {"id": "shop", "api": "0.4.0"},
            "requires": {"server_api": ">=0.4, <1", "server": ["ledger>=2"]},
        },
    ]})
}

async fn next_frame<S>(ws: &mut S) -> Frame
where
    S: StreamExt<Item = Result<Message, tungstenite::Error>> + Unpin,
{
    loop {
        match ws.next().await.expect("open").expect("message") {
            Message::Text(t) => return proto::parse_frame(&t, proto::MAX_FRAME).expect("frame"),
            Message::Ping(_) | Message::Pong(_) => {}
            other => panic!("unexpected {other:?}"),
        }
    }
}

#[tokio::test]
async fn a_zone_links_by_claim_and_answers_a_relayed_request() {
    let s = site("e2e", true).await;

    let (status, code) = s
        .call(
            Method::POST,
            "/api/me/link-codes",
            Some(json!({"kind": "claim"})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{code}");
    assert_eq!(code["kind"], "claim");
    let typed = code["code"].as_str().expect("code").to_lowercase(); // as a person might type it

    let mut ws = s.dial(true).await.expect("dial");
    let hello = Frame::Hello {
        protocol: 1,
        software: Software {
            name: "test-zone".into(),
            version: "1.0.0".into(),
        },
        ops: site_link::READ_OPS.iter().map(|o| o.to_string()).collect(),
        scopes: vec!["read".into()],
        zone_id: None,
        claim: Some(Claim {
            code: proto::normalize_code(&typed).expect("normal form"),
            name: Some("Nova".into()),
        }),
    };
    ws.send(Message::Text(hello.to_text().into()))
        .await
        .expect("send");
    let Frame::Welcome {
        zone_id, binding, ..
    } = next_frame(&mut ws).await
    else {
        panic!("welcome");
    };
    let binding = binding.expect("the claimer is bound");

    let (status, zones) = s.call(Method::GET, "/api/me/zones", None).await;
    assert_eq!(status, StatusCode::OK);
    let z = &zones["zones"][0];
    assert_eq!(
        (
            z["zone_id"].as_str(),
            z["owner"].as_bool(),
            z["online"].as_bool()
        ),
        (Some(zone_id.as_str()), Some(true), Some(true))
    );
    assert_eq!(z["bindings"][0]["name"], "Nova");

    // The page asks for the zone's info; the zone answers the relayed request.
    let ops = format!("/api/me/zones/{zone_id}/ops");
    let app = s.call(Method::POST, &ops, Some(json!({"op": "zone_info"})));
    let zone = async {
        let Frame::Req {
            id, op, binding: b, ..
        } = next_frame(&mut ws).await
        else {
            panic!("req");
        };
        assert_eq!((op.as_str(), b.as_str()), ("zone_info", binding.as_str()));
        let mut ok = serde_json::Map::new();
        ok.insert("name".into(), json!("Test Zone"));
        ok.insert("players".into(), json!(3));
        let res = Frame::Res {
            id,
            ok: Some(ok),
            error: None,
        };
        ws.send(Message::Text(res.to_text().into()))
            .await
            .expect("send");
    };
    let ((status, answer), ()) = tokio::join!(app, zone);
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["ok"]["players"], 3);

    // The zone's refusal reaches the page with its code.
    let app = s.call(
        Method::POST,
        &ops,
        Some(json!({"op": "get_settings", "args": {"arena": "0"}})),
    );
    let zone = async {
        let Frame::Req { id, .. } = next_frame(&mut ws).await else {
            panic!("req");
        };
        let res = Frame::Res {
            id,
            ok: None,
            error: Some(proto::ErrorObj::new("forbidden", "Not in that arena.")),
        };
        ws.send(Message::Text(res.to_text().into()))
            .await
            .expect("send");
    };
    let ((status, answer), ()) = tokio::join!(app, zone);
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        (
            answer["error"]["code"].as_str(),
            answer["error"]["zone_code"].as_str()
        ),
        (Some("zone_error"), Some("forbidden"))
    );

    // The owner revokes it: the zone hears `revoked` and the connection ends.
    let (status, _) = s
        .call(Method::DELETE, &format!("/api/me/zones/{zone_id}"), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(next_frame(&mut ws).await, Frame::Revoked);
    let (_, zones) = s.call(Method::GET, "/api/me/zones", None).await;
    assert_eq!(zones["zones"], json!([]));
}

#[tokio::test]
async fn a_dial_without_the_subprotocol_is_refused() {
    let s = site("subprotocol", true).await;
    assert!(s.dial(false).await.is_err());
}

#[tokio::test]
async fn without_a_link_key_the_link_is_off() {
    let s = site("off", false).await;
    let (status, body) = s.call(Method::GET, "/api/me/zones", None).await;
    assert_eq!(
        (status, body["error"]["code"].as_str()),
        (StatusCode::SERVICE_UNAVAILABLE, Some("link_off"))
    );
    assert!(s.dial(true).await.is_err());
}

#[tokio::test]
async fn zone_calls_need_a_session() {
    let mut s = site("session", true).await;
    s.session = "not a session".into();
    let (status, _) = s.call(Method::GET, "/api/me/zones", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = s
        .call(
            Method::POST,
            "/api/me/link-codes",
            Some(json!({"kind": "claim"})),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_connection_that_is_not_ready_in_time_is_closed() {
    let s = site("pre-auth", true).await;
    let mut ws = s.dial(true).await.expect("dial");
    let started = std::time::Instant::now();
    // The zone says nothing; the site closes it once PRE_AUTH has passed.
    let end = tokio::time::timeout(site_link::PRE_AUTH * 2, async {
        loop {
            match ws.next().await {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                Some(Ok(other)) => panic!("unexpected {other:?}"),
            }
        }
    })
    .await;
    assert!(end.is_ok(), "closed within twice PRE_AUTH");
    assert!(started.elapsed() >= site_link::PRE_AUTH - std::time::Duration::from_millis(500));
}

#[tokio::test]
async fn binds_sent_together_are_each_looked_at_after_the_pause() {
    let s = site("pipelined", true).await;
    let (_, code) = s
        .call(
            Method::POST,
            "/api/me/link-codes",
            Some(json!({"kind": "claim"})),
        )
        .await;
    let mut ws = s.dial(true).await.expect("dial");
    let hello = Frame::Hello {
        protocol: 1,
        software: Software {
            name: "test-zone".into(),
            version: "1.0.0".into(),
        },
        ops: Vec::new(),
        scopes: Vec::new(),
        zone_id: None,
        claim: Some(Claim {
            code: proto::normalize_code(code["code"].as_str().expect("code")).expect("code"),
            name: None,
        }),
    };
    ws.send(Message::Text(hello.to_text().into()))
        .await
        .expect("send");
    assert!(matches!(next_frame(&mut ws).await, Frame::Welcome { .. }));

    // Two wrong codes and then a right one, in one go before any answer. The site must not even
    // look at a code until the pause of the wrong one before it has passed, or a zone could guess
    // at full speed and only wait for the answers.
    let (_, right) = s
        .call(
            Method::POST,
            "/api/me/link-codes",
            Some(json!({"kind": "bind"})),
        )
        .await;
    let right = proto::normalize_code(right["code"].as_str().expect("code")).expect("code");
    let started = std::time::Instant::now();
    for (n, code) in ["ABCD0000".to_string(), "ABCD0001".to_string(), right]
        .into_iter()
        .enumerate()
    {
        let bind = Frame::Bind {
            reference: format!("r{n}"),
            code,
            name: "Nova".into(),
        };
        ws.send(Message::Text(bind.to_text().into()))
            .await
            .expect("send");
    }
    tokio::time::sleep(site_link::BIND_FAIL_PAUSE / 2).await;
    let (_, zones) = s.call(Method::GET, "/api/me/zones", None).await;
    assert_eq!(
        zones["zones"][0]["bindings"],
        json!([]),
        "the right code was not looked at during the first pause"
    );
    assert!(matches!(
        next_frame(&mut ws).await,
        Frame::BindFailed { .. }
    ));
    assert!(matches!(
        next_frame(&mut ws).await,
        Frame::BindFailed { .. }
    ));
    assert!(matches!(next_frame(&mut ws).await, Frame::Bound { .. }));
    let took = started.elapsed();
    assert!(
        took >= site_link::BIND_FAIL_PAUSE * 2 - std::time::Duration::from_millis(100),
        "each failed bind waited its pause: {took:?}"
    );
}

#[tokio::test]
async fn an_install_is_filled_in_from_the_catalogue_and_its_stages_arrive_as_events() {
    let s = site_with("install", true, Some((catalogue(), 20))).await;
    let (mut ws, zone_id) = s.linked_zone().await;
    let ops = format!("/api/me/zones/{zone_id}/ops");
    let sse = [("origin", ORIGIN), ("accept", "text/event-stream")];

    // The page names the bundle; it cannot say where it comes from.
    let (status, _, body) = s
        .post_raw(
            &ops,
            json!({"op": "install_feature", "args": {
                "id": "example.round-mode", "version": "0.2.0", "scope": "zone",
                "url": "https://elsewhere.example/x.zip"}}),
            &sse,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    // Only bundles on the list.
    let (status, _, body) = s
        .post_raw(
            &ops,
            json!({"op": "install_feature", "args": {
                "id": "example.round-mode", "version": "9.9.9", "scope": "zone"}}),
            &sse,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert!(body.contains("not_official"), "{body}");
    // A change of features needs the site's own Origin.
    let (status, _, body) = s
        .post_raw(
            &ops,
            json!({"op": "install_feature", "args": {
                "id": "example.round-mode", "version": "0.2.0", "scope": "zone"}}),
            &[("accept", "text/event-stream")],
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.contains("bad_origin"), "{body}");

    let app = s.post_raw(
        &ops,
        json!({"op": "install_feature", "args": {
            "id": "example.round-mode", "version": "0.2.0", "scope": "zone"}}),
        &sse,
    );
    let zone = async {
        let Frame::Req { id, op, args, .. } = next_frame(&mut ws).await else {
            panic!("req");
        };
        assert_eq!(op, "install_feature");
        assert_eq!(
            (
                args["url"].as_str(),
                args["sha256"].as_str(),
                args["signature"].as_str()
            ),
            (
                Some("https://example.org/features/files/example.round-mode-0.2.0.feature.zip"),
                Some(SHA),
                Some("feature-bundle-signature 1\nkey 00\nsig 00\n")
            ),
            "the site filled in the bundle from its list"
        );
        // Repeated and backward stages are dropped: each reaches the page once, in order.
        for stage in [
            "fetching",
            "fetching",
            "checking",
            "fetching",
            "installing",
            "checking",
            "starting",
            "starting",
        ] {
            send(
                &mut ws,
                Frame::Progress {
                    id: id.clone(),
                    stage: stage.to_string(),
                },
            )
            .await;
        }
        // A stage for a request the site never sent is ignored.
        send(
            &mut ws,
            Frame::Progress {
                id: "r999".into(),
                stage: "fetching".into(),
            },
        )
        .await;
        send(
            &mut ws,
            Frame::Res {
                id,
                ok: ok(json!({"feature": {"id": "example.round-mode", "version": "0.2.0"}})),
                error: None,
            },
        )
        .await;
    };
    let ((status, ty, body), ()) = tokio::join!(app, zone);
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(ty.starts_with("text/event-stream"), "{ty}");
    let got = events(&body);
    let names: Vec<&str> = got.iter().map(|(e, _)| e.as_str()).collect();
    assert_eq!(
        names,
        ["progress", "progress", "progress", "progress", "done"]
    );
    let stages: Vec<&str> = got[..4]
        .iter()
        .map(|(_, d)| d["stage"].as_str().expect("stage"))
        .collect();
    assert_eq!(stages, proto::STAGES);
    assert_eq!(got[4].1["ok"]["feature"]["version"], "0.2.0");

    // A failed update ends with `failed`, carrying the zone's code and the error's other members.
    let app = s.post_raw(
        &ops,
        json!({"op": "update_feature", "args": {"id": "example.shop", "version": "1.0.0"}}),
        &sse,
    );
    let zone = async {
        let Frame::Req { id, .. } = next_frame(&mut ws).await else {
            panic!("req");
        };
        send(
            &mut ws,
            Frame::Progress {
                id: id.clone(),
                stage: "fetching".into(),
            },
        )
        .await;
        let mut e = proto::ErrorObj::new("hash_mismatch", "The bundle is not the one listed.");
        e.detail.insert("stage".into(), json!("fetching"));
        e.detail.insert("rolled_back".into(), json!(false));
        send(
            &mut ws,
            Frame::Res {
                id,
                ok: None,
                error: Some(e),
            },
        )
        .await;
    };
    let ((status, _, body), ()) = tokio::join!(app, zone);
    assert_eq!(status, StatusCode::OK, "{body}");
    let got = events(&body);
    assert_eq!(got.len(), 2, "{body}");
    assert_eq!(got[1].0, "failed");
    let err = &got[1].1["error"];
    assert_eq!(
        (
            err["zone_code"].as_str(),
            err["detail"]["stage"].as_str(),
            err["detail"]["rolled_back"].as_bool()
        ),
        (Some("hash_mismatch"), Some("fetching"), Some(false))
    );

    // Without asking for events, a feature op is answered as JSON, its error's members kept.
    let app = s.call(
        Method::POST,
        &ops,
        Some(json!({"op": "remove_feature", "args": {"id": "example.shop"}})),
    );
    let zone = async {
        let Frame::Req { id, op, .. } = next_frame(&mut ws).await else {
            panic!("req");
        };
        assert_eq!(op, "remove_feature");
        let mut e = proto::ErrorObj::new("in_use", "Another feature needs it.");
        e.detail.insert("by".into(), json!(["example.round-mode"]));
        send(
            &mut ws,
            Frame::Res {
                id,
                ok: None,
                error: Some(e),
            },
        )
        .await;
    };
    let ((status, answer), ()) = tokio::join!(app, zone);
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(
        answer["error"]["detail"]["by"],
        json!(["example.round-mode"])
    );

    // Only the spec's members pass, and a detail too large is dropped, saying so.
    for (extra, huge) in [(true, false), (false, true)] {
        let app = s.call(
            Method::POST,
            &ops,
            Some(json!({"op": "remove_feature", "args": {"id": "example.shop"}})),
        );
        let zone = async {
            let Frame::Req { id, .. } = next_frame(&mut ws).await else {
                panic!("req");
            };
            let mut e = proto::ErrorObj::new("in_use", "Another feature needs it.");
            e.detail.insert("stage".into(), Value::Null);
            if extra {
                e.detail
                    .insert("padding".into(), json!("x".repeat(100_000)));
            }
            if huge {
                let by: Vec<String> = (0..64)
                    .map(|n| format!("example.{n}-{}", "y".repeat(200)))
                    .collect();
                e.detail.insert("by".into(), json!(by));
            }
            send(
                &mut ws,
                Frame::Res {
                    id,
                    ok: None,
                    error: Some(e),
                },
            )
            .await;
        };
        let ((status, answer), ()) = tokio::join!(app, zone);
        assert_eq!(status, StatusCode::CONFLICT, "{answer}");
        let d = &answer["error"]["detail"];
        if extra {
            assert_eq!(d, &json!({"stage": null}), "only the spec's members");
        } else {
            assert_eq!(d, &json!({"omitted": true}), "over the cap");
        }
    }
}

#[tokio::test]
async fn a_feature_op_needs_the_account_s_own_zone_binding_and_the_site_s_origin() {
    let s = site_with("feature-auth", true, Some((catalogue(), 20))).await;
    let (mut ws, zone_id) = s.linked_zone().await;
    let ops = format!("/api/me/zones/{zone_id}/ops");
    let install = json!({"op": "install_feature", "args": {
        "id": "example.round-mode", "version": "0.2.0", "scope": "zone"}});

    // Another account cannot reach a zone it has nothing in.
    let (status, answer) = s
        .call_as(&s.other, Method::POST, &ops, Some(install.clone()))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{answer}");
    assert_eq!(answer["error"]["code"], "not_found");

    // That account binds a player there; the owner cannot act as that binding.
    let (_, code) = s
        .call_as(
            &s.other,
            Method::POST,
            "/api/me/link-codes",
            Some(json!({"kind": "bind"})),
        )
        .await;
    send(
        &mut ws,
        Frame::Bind {
            reference: "b1".into(),
            code: proto::normalize_code(code["code"].as_str().expect("code")).expect("code"),
            name: "Vega".into(),
        },
    )
    .await;
    let Frame::Bound { binding, .. } = next_frame(&mut ws).await else {
        panic!("bound");
    };
    let mut as_theirs = install.clone();
    as_theirs["binding"] = json!(binding);
    let (status, answer) = s.call(Method::POST, &ops, Some(as_theirs)).await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["code"], "no_binding");

    // A change from another site is refused before it reaches the zone.
    let (status, _, body) = s
        .post_raw(&ops, install, &[("origin", "https://elsewhere.example")])
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.contains("bad_origin"), "{body}");
    let quiet =
        tokio::time::timeout(std::time::Duration::from_millis(200), next_frame(&mut ws)).await;
    assert!(quiet.is_err(), "nothing was relayed");
}

#[tokio::test]
async fn feature_ops_are_limited_per_account_and_zone() {
    let s = site_with("feature-limit", true, Some((catalogue(), 2))).await;
    let (mut ws, zone_id) = s.linked_zone().await;
    let ops = format!("/api/me/zones/{zone_id}/ops");
    for _ in 0..2 {
        let app = s.call(
            Method::POST,
            &ops,
            Some(json!({"op": "remove_feature", "args": {"id": "example.shop"}})),
        );
        let zone = async {
            let Frame::Req { id, .. } = next_frame(&mut ws).await else {
                panic!("req");
            };
            send(
                &mut ws,
                Frame::Res {
                    id,
                    ok: ok(json!({"removed": "example.shop", "data_deleted": false})),
                    error: None,
                },
            )
            .await;
        };
        let ((status, _), ()) = tokio::join!(app, zone);
        assert_eq!(status, StatusCode::OK);
    }
    let (status, answer) = s
        .call(
            Method::POST,
            &ops,
            Some(json!({"op": "remove_feature", "args": {"id": "example.shop"}})),
        )
        .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{answer}");
    assert_eq!(answer["error"]["code"], "rate_limited");
    // A preview changes nothing, so it is not limited.
    let app = s.call(
        Method::POST,
        &ops,
        Some(json!({"op": "configure_feature", "args": {"id": "example.shop", "target": "zone", "settings": {}, "preview": true}})),
    );
    let zone = async {
        let Frame::Req { id, .. } = next_frame(&mut ws).await else {
            panic!("req");
        };
        send(
            &mut ws,
            Frame::Res {
                id,
                ok: ok(json!({"changes": []})),
                error: None,
            },
        )
        .await;
    };
    let ((status, _), ()) = tokio::join!(app, zone);
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn the_catalogue_is_marked_for_what_the_zone_can_run() {
    let s = site_with("catalogue", true, Some((catalogue(), 20))).await;
    let (mut ws, zone_id) = s.linked_zone().await;
    let path = format!("/api/me/zones/{zone_id}/catalogue");

    // A binding with no feature rights there is refused list_features: `forbidden`, or since
    // zone-link 0.5.0 `owner_route_removed` for an arena's owner when the zone lets owners add
    // only the features it lists.
    for (reports, sees, refusal) in [
        (true, true, ""),
        (false, true, ""),
        (true, false, "forbidden"),
        (true, false, "owner_route_removed"),
    ] {
        let app = s.call(Method::GET, &path, None);
        let zone = async {
            let Frame::Req { id, op, .. } = next_frame(&mut ws).await else {
                panic!("req");
            };
            assert_eq!(op, "zone_info");
            let mut info =
                json!({"name": "Test Zone", "scopes": ["read", "features"], "players": 0});
            if reports {
                info["server_api"] = json!("0.5.0");
                info["capabilities"] = json!({"ledger": 1});
                info["modules"] = json!({"round_mode": "example.round-mode"});
            }
            send(
                &mut ws,
                Frame::Res {
                    id,
                    ok: ok(info),
                    error: None,
                },
            )
            .await;
            let Frame::Req { id, op, .. } = next_frame(&mut ws).await else {
                panic!("req");
            };
            assert_eq!(op, "list_features");
            if sees {
                let list = json!({"blocked": false, "features": [
                    {"id": "example.round-mode", "version": "0.1.0"}]});
                send(
                    &mut ws,
                    Frame::Res {
                        id,
                        ok: ok(list),
                        error: None,
                    },
                )
                .await;
            } else {
                let e = proto::ErrorObj::new(refusal, "No feature rights here.");
                send(
                    &mut ws,
                    Frame::Res {
                        id,
                        ok: None,
                        error: Some(e),
                    },
                )
                .await;
            }
        };
        let ((status, body), ()) = tokio::join!(app, zone);
        assert_eq!(status, StatusCode::OK, "{body}");
        let f = &body["features"];
        assert_eq!(f[0]["id"], "example.round-mode");
        assert_eq!(
            f[0]["name"], "Round mode",
            "the list's own members are kept"
        );
        if !sees {
            // The catalogue still comes, with what is installed unknown.
            assert_eq!(body["installed_known"], false, "{refusal}: {body}");
            assert_eq!(body["blocked"], Value::Null);
            assert_eq!(f[0]["installed"], Value::Null);
            assert_eq!(f[0]["runnable"], Value::Null);
            continue;
        }
        assert_eq!(body["installed_known"], true);
        assert_eq!(f[0]["installed"], "0.1.0");
        if reports {
            assert_eq!(f[0]["runnable"], true, "{body}");
            assert_eq!(f[1]["runnable"], false, "{body}");
            assert_eq!(f[1]["unmet"][0]["kind"], "capability");
            assert_eq!(f[1]["unmet"][0]["have"], "1");
        } else {
            assert_eq!(f[0]["runnable"], Value::Null, "{body}");
            assert!(f[0]["reason"].is_string());
        }
    }
}

// --- arenas (zone-link 0.3.0) -------------------------------------------------------------------

/// The zone's side of one relayed request: checks its op and args, and answers it.
async fn answer_one(ws: &mut Ws, op: &str, args: Value, answer: Result<Value, Value>) {
    let Frame::Req {
        id,
        op: got,
        args: a,
        ..
    } = next_frame(ws).await
    else {
        panic!("req");
    };
    assert_eq!((got.as_str(), Value::Object(a)), (op, args));
    let (ok, error) = match answer {
        Ok(v) => (ok(v), None),
        Err(e) => (None, Some(serde_json::from_value(e).expect("error"))),
    };
    send(ws, Frame::Res { id, ok, error }).await;
}

fn record(name: &str, state: &str) -> Value {
    json!({"name": name, "owner": "nova", "state": state, "template": "default",
           "pitch": "One on one, warbirds only.", "reason": null})
}

impl Site {
    /// A GET with no session or Origin, as anyone on the web sends it.
    /// A public GET, optionally with If-None-Match: the status, headers and body text.
    async fn public_full(
        &self,
        path: &str,
        if_none_match: Option<&str>,
    ) -> (StatusCode, axum::http::HeaderMap, String) {
        let mut b = Request::builder().uri(path);
        if let Some(t) = if_none_match {
            b = b.header(header::IF_NONE_MATCH, t);
        }
        let mut req = b.body(Body::empty()).expect("request");
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([192, 0, 2, 7], 40000))));
        let res = self.app.clone().oneshot(req).await.expect("response");
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = res.into_body().collect().await.expect("body").to_bytes();
        (
            status,
            headers,
            String::from_utf8_lossy(&bytes).into_owned(),
        )
    }

    async fn public(&self, path: &str) -> (StatusCode, Value) {
        let mut req = Request::builder()
            .uri(path)
            .body(Body::empty())
            .expect("request");
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([192, 0, 2, 7], 40000))));
        let res = self.app.clone().oneshot(req).await.expect("response");
        let status = res.status();
        let bytes = res.into_body().collect().await.expect("body").to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }
}

#[tokio::test]
async fn every_arena_op_is_relayed_for_the_account_s_binding() {
    let s = site("arena-relay", true).await;
    let (mut ws, zone_id) = s.linked_zone().await;
    let ops = format!("/api/me/zones/{zone_id}/ops");
    let cases = [
        (
            "request_arena",
            json!({"name": "duel-pit", "pitch": "One on one, warbirds only."}),
            json!({"arena": record("duel-pit", "requested")}),
        ),
        (
            "arena_status",
            json!({"name": "duel-pit"}),
            json!({"arena": record("duel-pit", "requested")}),
        ),
        (
            "list_my_arenas",
            json!({}),
            json!({"arenas": [record("duel-pit", "requested")]}),
        ),
        ("arena_log", json!({"after": 0}), json!({"events": []})),
        (
            "approve_arena",
            json!({"name": "duel-pit"}),
            json!({"arena": record("duel-pit", "active")}),
        ),
        (
            "decline_arena",
            json!({"name": "duel-pit", "reason": "Too close to another."}),
            json!({"arena": record("duel-pit", "declined")}),
        ),
        (
            "suspend_arena",
            json!({"name": "duel-pit", "reason": "Offensive map."}),
            json!({"arena": record("duel-pit", "suspended")}),
        ),
        (
            "archive_arena",
            json!({"name": "duel-pit"}),
            json!({"arena": record("duel-pit", "archived")}),
        ),
        (
            "revive_arena",
            json!({"name": "duel-pit"}),
            json!({"arena": record("duel-pit", "active")}),
        ),
        (
            "transfer_arena",
            json!({"name": "duel-pit", "to": "orion"}),
            json!({"arena": record("duel-pit", "active")}),
        ),
        // zone-link 0.20.1: an arena from the zone's configuration gets its first owner.
        (
            "adopt_arena",
            json!({"name": "duel-pit", "to": "orion", "pitch": "Two pilots, one pit."}),
            json!({"arena": record("duel-pit", "active")}),
        ),
        // zone-link 0.21.0: staff make an arena past every limit, and set a player's own limit.
        (
            "create_arena",
            json!({"name": "duel-pit", "to": "nova", "pitch": "One on one, warbirds only.",
                   "template": "default"}),
            json!({"arena": record("duel-pit", "active")}),
        ),
        (
            "set_arena_limit",
            json!({"player": "Nova", "per_player": 3}),
            json!({"player": "nova", "per_player": 3}),
        ),
        (
            "list_arena_limits",
            json!({}),
            json!({"limits": [{"player": "nova", "per_player": 3}]}),
        ),
        // The owner writes and arena_content (zone-link 0.4.0).
        (
            "set_arena_settings",
            json!({"name": "duel-pit", "changes": [
                {"section": "Misc", "key": "TeamMaxMines", "value": "4"}]}),
            json!({"arena": record("duel-pit", "active"),
                   "settings": [{"section": "Misc", "key": "TeamMaxMines", "value": "4"}]}),
        ),
        (
            "set_arena_map",
            json!({"name": "duel-pit", "map": "pit.lvl",
                   "url": "https://files.example.org/u/0123456789abcdef0123456789abcdef.lvl",
                   "sha256": SHA}),
            json!({"arena": record("duel-pit", "active"), "applied": true}),
        ),
        (
            "add_arena_file",
            json!({"name": "duel-pit", "file": "walls.lvz",
                   "url": "https://files.example.org/u/0123456789abcdef0123456789abcdef.lvz",
                   "sha256": SHA}),
            json!({"arena": record("duel-pit", "active")}),
        ),
        (
            "remove_arena_file",
            json!({"name": "duel-pit", "file": "walls.lvz"}),
            json!({"arena": record("duel-pit", "active")}),
        ),
        (
            "set_arena_pack",
            json!({"name": "duel-pit",
                   "url": "https://files.example.org/u/0123456789abcdef0123456789abcdef.zip",
                   "sha256": SHA}),
            json!({"arena": record("duel-pit", "active"),
                   "pack": {"id": "example.owner-skin", "version": "1.0.0", "sha256": SHA}}),
        ),
        (
            "arena_content",
            json!({"name": "duel-pit"}),
            json!({"arena": record("duel-pit", "active"), "map": null, "files": [],
                   "pack": null, "settings": []}),
        ),
        // The bot ops (zone-link 0.6.0).
        ("list_bots", json!({"name": "duel-pit"}), bot_list(&[])),
        (
            "set_bots",
            json!({"name": "duel-pit", "changes": [
                {"do": "add", "bot": "Kestrel", "ship": 1, "behaviour": "patrol", "team": 0,
                 "priority": 5, "route": [[512, 512], [600, 512]]},
                {"do": "match", "team": 0, "size": 2}]}),
            bot_list(&["Kestrel"]),
        ),
        // The co-moderator ops (zone-link 0.10.0).
        (
            "add_arena_comod",
            json!({"name": "duel-pit", "player": "Rhea"}),
            json!({"arena": with_comods(record("duel-pit", "active"), &["rhea"])}),
        ),
        (
            "remove_arena_comod",
            json!({"name": "duel-pit", "player": "rhea"}),
            json!({"arena": record("duel-pit", "active")}),
        ),
        // The owner feature ops (zone-link 0.5.0); install_arena_feature, which the site fills in
        // from its catalogue, has a test of its own.
        (
            "set_arena_feature_settings",
            json!({"name": "duel-pit", "id": "example.round-mode",
                   "settings": {"RoundSecs": "240"}}),
            json!({"arena": "duel-pit", "changes": [], "feature": {"id": "example.round-mode"}}),
        ),
        (
            "remove_arena_feature",
            json!({"name": "duel-pit", "id": "example.round-mode"}),
            json!({"arena": "duel-pit", "removed": "example.round-mode"}),
        ),
        // The control ops (zone-link 0.16.0).
        ("arena_controls", json!({"name": "duel-pit"}), controls()),
        (
            "set_arena_privacy",
            json!({"name": "duel-pit", "privacy": "invite", "invited": ["Rhea"]}),
            controls(),
        ),
        (
            "restart_arena",
            json!({"name": "duel-pit", "at": 1_800_000_600_u64}),
            controls(),
        ),
        ("cancel_restart", json!({"name": "duel-pit"}), controls()),
        (
            "set_arena_messages",
            json!({"name": "duel-pit", "greeting": "Welcome.",
                   "timed": [{"text": "Flags at 10.", "every": 600}]}),
            controls(),
        ),
        // The owner script ops (zone-link 0.27.0).
        (
            "list_arena_scripts",
            json!({"name": "duel-pit"}),
            json!({"arena": "duel-pit", "scripts": [script_entry()],
                   "store_bytes": 0, "store_max": 65536}),
        ),
        (
            "get_arena_script",
            json!({"name": "duel-pit", "script": "game"}),
            json!({"arena": "duel-pit", "script": script_entry(), "source": "print('hi')"}),
        ),
        (
            "set_arena_script",
            json!({"name": "duel-pit", "script": "game", "source": "print('hi')"}),
            json!({"arena": "duel-pit", "script": script_entry()}),
        ),
        (
            "remove_arena_script",
            json!({"name": "duel-pit", "script": "game"}),
            json!({"arena": "duel-pit", "scripts": []}),
        ),
        (
            "set_arena_script_enabled",
            json!({"name": "duel-pit", "script": "game", "enabled": false}),
            json!({"arena": "duel-pit", "script": script_entry()}),
        ),
        (
            "arena_script_log",
            json!({"name": "duel-pit", "script": "game"}),
            json!({"arena": "duel-pit",
                   "lines": [{"at": 1_800_000_000_u64, "script": "game", "line": "hi"}]}),
        ),
        (
            "wipe_arena_script_data",
            json!({"name": "duel-pit", "confirm": "duel-pit"}),
            json!({"arena": "duel-pit", "store_bytes": 0}),
        ),
        // The owner timer ops (zone-link 0.32.0).
        (
            "get_arena_timers",
            json!({"name": "duel-pit"}),
            json!({"arena": "duel-pit", "timers": [timer()]}),
        ),
        (
            "set_arena_timers",
            json!({"name": "duel-pit", "timers": [timer()]}),
            json!({"arena": "duel-pit", "timers": [timer()]}),
        ),
        // The owner look ops (zone-link 0.41.0).
        (
            "arena_zone_packs",
            json!({"name": "duel-pit"}),
            json!({"arena": "duel-pit", "packs": [zone_pack_look()]}),
        ),
        (
            "set_arena_zone_pack",
            json!({"name": "duel-pit", "pack_id": "example.hud",
                   "settings": {"accent": "teal"}}),
            json!({"arena": "duel-pit", "changes": [], "pack": zone_pack_look()}),
        ),
    ];
    assert_eq!(cases.len() + 1, site_link::ARENA_OPS.len());
    for (op, args, result) in cases {
        let app = s.call(Method::POST, &ops, Some(json!({"op": op, "args": args})));
        let zone = answer_one(&mut ws, op, args.clone(), Ok(result.clone()));
        let ((status, answer), ()) = tokio::join!(app, zone);
        assert_eq!(status, StatusCode::OK, "{op}: {answer}");
        assert_eq!(answer["ok"], result, "{op}");
    }
}

#[tokio::test]
async fn arena_staff_ops_are_the_zone_s_to_allow_and_its_refusals_reach_the_page() {
    let s = site("arena-gate", true).await;
    let (mut ws, zone_id) = s.linked_zone().await;
    let ops = format!("/api/me/zones/{zone_id}/ops");

    // The bound player's group lacks zonelink_arenas: the zone refuses, the site says so.
    let approve = json!({"name": "duel-pit"});
    let app = s.call(
        Method::POST,
        &ops,
        Some(json!({"op": "approve_arena", "args": approve})),
    );
    let zone = answer_one(
        &mut ws,
        "approve_arena",
        approve.clone(),
        Err(json!({
        "code": "forbidden", "message": "Your group may not decide arenas."})),
    );
    let ((status, answer), ()) = tokio::join!(app, zone);
    assert_eq!(status, StatusCode::FORBIDDEN, "{answer}");
    assert_eq!(
        (
            answer["error"]["code"].as_str(),
            answer["error"]["zone_code"].as_str()
        ),
        (Some("zone_error"), Some("forbidden"))
    );

    // zone-link 0.20.1: adopt_arena's refusals reach the page with the zone's own code.
    let adopt = json!({"name": "duel-pit", "to": "orion", "pitch": "Two pilots, one pit."});
    for (code, want) in [
        ("forbidden", StatusCode::FORBIDDEN),
        ("name_refused", StatusCode::CONFLICT),
    ] {
        let app = s.call(
            Method::POST,
            &ops,
            Some(json!({"op": "adopt_arena", "args": adopt})),
        );
        let zone = answer_one(
            &mut ws,
            "adopt_arena",
            adopt.clone(),
            Err(json!({"code": code, "message": "No."})),
        );
        let ((status, answer), ()) = tokio::join!(app, zone);
        assert_eq!(status, want, "{code}: {answer}");
        assert_eq!(
            (
                answer["error"]["code"].as_str(),
                answer["error"]["zone_code"].as_str()
            ),
            (Some("zone_error"), Some(code)),
            "{answer}"
        );
    }

    // zone-link 0.21.0: create_arena's and set_arena_limit's refusals reach the page with the
    // zone's own code.
    let create = json!({"name": "duel-pit", "to": "orion"});
    let limit = json!({"player": "orion", "per_player": null});
    for (op, args, code, want) in [
        ("create_arena", &create, "forbidden", StatusCode::FORBIDDEN),
        ("create_arena", &create, "name_taken", StatusCode::CONFLICT),
        (
            "create_arena",
            &create,
            "unknown_player",
            StatusCode::CONFLICT,
        ),
        (
            "set_arena_limit",
            &limit,
            "forbidden",
            StatusCode::FORBIDDEN,
        ),
        (
            "set_arena_limit",
            &limit,
            "unknown_player",
            StatusCode::CONFLICT,
        ),
        (
            "list_arena_limits",
            &json!({}),
            "forbidden",
            StatusCode::FORBIDDEN,
        ),
    ] {
        let app = s.call(Method::POST, &ops, Some(json!({"op": op, "args": args})));
        let zone = answer_one(
            &mut ws,
            op,
            args.clone(),
            Err(json!({"code": code, "message": "No."})),
        );
        let ((status, answer), ()) = tokio::join!(app, zone);
        assert_eq!(status, want, "{op} {code}: {answer}");
        assert_eq!(
            (
                answer["error"]["code"].as_str(),
                answer["error"]["zone_code"].as_str()
            ),
            (Some("zone_error"), Some(code)),
            "{op}: {answer}"
        );
    }

    // An arena refusal keeps which limit it was.
    let req = json!({"name": "duel-pit", "pitch": "One on one."});
    let app = s.call(
        Method::POST,
        &ops,
        Some(json!({"op": "request_arena", "args": req})),
    );
    let zone = answer_one(
        &mut ws,
        "request_arena",
        req.clone(),
        Err(json!({
        "code": "limit_reached", "message": "You have an arena already.", "limit": "per_player"})),
    );
    let ((status, answer), ()) = tokio::join!(app, zone);
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    assert_eq!(answer["error"]["zone_code"], "limit_reached");
    assert_eq!(answer["error"]["detail"]["limit"], "per_player", "{answer}");

    // A change from another site, and another account's request, never reach the zone.
    for (op, args) in [
        ("suspend_arena", json!({"name": "duel-pit", "reason": "x"})),
        ("create_arena", json!({"name": "duel-pit"})),
        (
            "set_arena_limit",
            json!({"player": "orion", "per_player": 9}),
        ),
    ] {
        let (status, _, body) = s
            .post_raw(
                &ops,
                json!({"op": op, "args": args}),
                &[("origin", "https://elsewhere.example")],
            )
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{op}: {body}");
        assert!(body.contains("bad_origin"), "{op}: {body}");
    }
    let (status, _) = s
        .call_as(
            &s.other,
            Method::POST,
            &ops,
            Some(json!({"op": "list_my_arenas", "args": {}})),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let quiet =
        tokio::time::timeout(std::time::Duration::from_millis(200), next_frame(&mut ws)).await;
    assert!(quiet.is_err(), "nothing was relayed");
}

#[tokio::test]
async fn arena_requests_are_limited_per_account_and_a_refused_name_is_not_counted() {
    let s = site("arena-limit", true).await;
    let (mut ws, zone_id) = s.linked_zone().await;
    let ops = format!("/api/me/zones/{zone_id}/ops");
    let limit = Scope::ArenaRequests.default_limit().burst as usize;
    let names = [
        "arena-a", "arena-b", "arena-c", "arena-d", "arena-e", "arena-f", "arena-g",
    ];
    let mut names = names.iter();
    let mut ask = async |code: &str| {
        let args = json!({"name": names.next().expect("a name"), "pitch": "p"});
        let app = s.call(
            Method::POST,
            &ops,
            Some(json!({"op": "request_arena", "args": args})),
        );
        let zone = answer_one(
            &mut ws,
            "request_arena",
            args.clone(),
            Err(json!({
            "code": code, "message": "No.", "limit": "per_day"})),
        );
        let ((status, _), ()) = tokio::join!(app, zone);
        assert_eq!(status, StatusCode::CONFLICT);
    };
    // Names the zone will not take cost nothing; other refusals count.
    for _ in 0..limit {
        ask("name_taken").await;
    }
    ask("name_refused").await;
    for _ in 0..limit {
        ask("limit_reached").await;
    }
    let (status, answer) = s
        .call(
            Method::POST,
            &ops,
            Some(json!({"op": "request_arena", "args": {"name": "late", "pitch": "p"}})),
        )
        .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{answer}");
    assert_eq!(answer["error"]["code"], "rate_limited");
    // Reading is not held back by it.
    let app = s.call(
        Method::POST,
        &ops,
        Some(json!({"op": "list_my_arenas", "args": {}})),
    );
    let zone = answer_one(
        &mut ws,
        "list_my_arenas",
        json!({}),
        Ok(json!({"arenas": []})),
    );
    let ((status, _), ()) = tokio::join!(app, zone);
    assert_eq!(status, StatusCode::OK);
}

/// zone-link 0.21.0: `create_arena` is a staff op, charged to the arena staff ops' limit and never
/// to the account's `request_arena`s, so staff making arenas are not held to 3 a day.
#[tokio::test]
async fn create_arena_counts_as_a_staff_op_and_not_as_a_request() {
    let s = site("arena-create-limit", true).await;
    let (mut ws, zone_id) = s.linked_zone().await;
    let ops = format!("/api/me/zones/{zone_id}/ops");
    let staff = Scope::ArenaOps.default_limit().burst as usize;
    assert!(
        staff > Scope::ArenaRequests.default_limit().burst as usize,
        "more arenas than a day's requests"
    );
    for i in 0..staff {
        let args = json!({"name": format!("made-{}", (b'a' + (i % 26) as u8) as char)});
        let app = s.call(
            Method::POST,
            &ops,
            Some(json!({"op": "create_arena", "args": args})),
        );
        // A request the site holds back never reaches the zone: don't wait for it forever.
        let zone = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            answer_one(
                &mut ws,
                "create_arena",
                args.clone(),
                Ok(json!({"arena": record("made", "active")})),
            ),
        );
        let ((status, answer), _) = tokio::join!(app, zone);
        assert_eq!(status, StatusCode::OK, "{i}: {answer}");
    }
    // The staff ops' limit is reached, for create_arena as for any staff op.
    for (op, args) in [
        ("create_arena", json!({"name": "late"})),
        ("approve_arena", json!({"name": "late"})),
    ] {
        let (status, answer) = s
            .call(Method::POST, &ops, Some(json!({"op": op, "args": args})))
            .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{op}: {answer}");
        assert_eq!(answer["error"]["code"], "rate_limited");
    }
    // None of them was a request: the account may still ask for an arena.
    let args = json!({"name": "asked", "pitch": "p"});
    let app = s.call(
        Method::POST,
        &ops,
        Some(json!({"op": "request_arena", "args": args})),
    );
    let zone = answer_one(
        &mut ws,
        "request_arena",
        args.clone(),
        Ok(json!({"arena": record("asked", "requested")})),
    );
    let ((status, answer), ()) = tokio::join!(app, zone);
    assert_eq!(status, StatusCode::OK, "{answer}");
}

fn event(seq: u64, arena: &str, kind: &str, reason: Option<&str>) -> Frame {
    let Value::Object(event) = json!({"seq": seq, "at": 1_800_000_000 + seq, "arena": arena,
        "kind": kind, "owner": "nova", "by": if kind == "requested" { "nova" } else { "rhea" },
        "reason": reason})
    else {
        unreachable!()
    };
    Frame::ArenaEvent {
        event,
        record: None,
    }
}

#[tokio::test]
async fn the_public_arena_list_and_log_show_what_the_zone_sent_and_nothing_private() {
    let s = site("arena-public", true).await;
    let (mut ws, zone_id) = s.linked_zone().await;
    for f in [
        event(1, "duel-pit", "requested", None),
        event(2, "duel-pit", "approved", None),
        event(3, "duel-pit", "created", None),
        event(4, "racing", "requested", None),
        event(5, "racing", "declined", Some("Too close to another arena.")),
    ] {
        send(&mut ws, f).await;
    }
    // The pitch comes from a relayed answer's record.
    let ops = format!("/api/me/zones/{zone_id}/ops");
    let args = json!({"name": "duel-pit"});
    let app = s.call(
        Method::POST,
        &ops,
        Some(json!({"op": "arena_status", "args": args})),
    );
    let zone = answer_one(
        &mut ws,
        "arena_status",
        args.clone(),
        Ok(json!({"arena": record("duel-pit", "active")})),
    );
    let ((status, _), ()) = tokio::join!(app, zone);
    assert_eq!(status, StatusCode::OK);

    let (status, list) = s.public(&format!("/api/zones/{zone_id}/arenas")).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(
        list,
        json!({"arenas": [{"name": "duel-pit", "owner": "nova",
        "pitch": "One on one, warbirds only.", "created": 1_800_000_003, "comods": []}]})
    );

    let (status, log) = s.public(&format!("/api/zones/{zone_id}/arena-log")).await;
    assert_eq!(status, StatusCode::OK, "{log}");
    let events = log["events"].as_array().expect("events");
    assert_eq!(events.len(), 5);
    assert_eq!(
        events[4],
        json!({"seq": 5, "at": 1_800_000_005, "arena": "racing",
        "kind": "declined", "owner": "nova", "by": "rhea", "reason": "Too close to another arena."})
    );
    let (_, some) = s
        .public(&format!(
            "/api/zones/{zone_id}/arena-log?arena=racing&after=4"
        ))
        .await;
    assert_eq!(some["events"].as_array().map(Vec::len), Some(1), "{some}");

    // Nothing about the account or its binding: no email, pilot name or binding id.
    let text = format!("{list}{log}");
    for private in ["example.org", "Nova", "binding", "account", "192.0.2"] {
        assert!(!text.contains(private), "{private} in {text}");
    }

    // Not linked, not an arena name, not a known query member.
    let (status, _) = s.public("/api/zones/no-such-zone/arenas").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = s.public("/api/zones/no-such-zone/arena-log").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = s
        .public(&format!("/api/zones/{zone_id}/arena-log?arena=9lives"))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, _) = s
        .public(&format!("/api/zones/{zone_id}/arena-log?ip=1"))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// An event of an arena staff made with `create_arena` (zone-link 0.21.0) for `nova`: `requested`
/// and `approved` by the staff player, `created` by the zone, each with the record.
fn created_event(seq: u64, kind: &str) -> Frame {
    let by = if kind == "created" {
        Value::Null
    } else {
        json!("rhea")
    };
    let Value::Object(event) = json!({"seq": seq, "at": 1_800_000_000 + seq, "arena": "duel-pit",
        "kind": kind, "owner": "nova", "by": by, "reason": null})
    else {
        unreachable!()
    };
    let Value::Object(record) = record("duel-pit", "active") else {
        unreachable!()
    };
    Frame::ArenaEvent {
        event,
        record: Some(record),
    }
}

#[tokio::test]
async fn an_arena_staff_created_reaches_the_public_list_and_directory_as_an_approved_one() {
    let s = site("arena-created", true).await;
    let (mut ws, zone_id) = s.linked_zone().await;
    s.clock.advance(100);
    for (seq, kind) in [(1, "requested"), (2, "approved"), (3, "created")] {
        send(&mut ws, created_event(seq, kind)).await;
    }
    settle(&s, &mut ws, &zone_id).await;

    let (status, list) = s.public(&format!("/api/zones/{zone_id}/arenas")).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(
        list,
        json!({"arenas": [{"name": "duel-pit", "owner": "nova",
        "pitch": "One on one, warbirds only.", "created": 1_800_000_003, "comods": []}]})
    );
    let (status, log) = s.public(&format!("/api/zones/{zone_id}/arena-log")).await;
    assert_eq!(status, StatusCode::OK, "{log}");
    let by: Vec<&Value> = log["events"]
        .as_array()
        .expect("events")
        .iter()
        .map(|e| &e["by"])
        .collect();
    assert_eq!(by, [&json!("rhea"), &json!("rhea"), &Value::Null]);
    let (status, dir) = s.public("/api/arenas").await;
    assert_eq!(status, StatusCode::OK, "{dir}");
    assert_eq!(dir["arenas"][0]["arena"], "duel-pit", "{dir}");
    assert_eq!(dir["arenas"][0]["owner"], "nova", "{dir}");
    assert_eq!(dir["arenas"][0]["created_at"], 1_800_000_003, "{dir}");
}

#[tokio::test]
async fn the_public_arena_pages_are_limited_per_client_address() {
    let s = site("arena-public-limit", true).await;
    let (_ws, zone_id) = s.linked_zone().await;
    let burst = Scope::PublicArenas.default_limit().burst;
    for i in 0..burst {
        let path = if i % 2 == 0 { "arenas" } else { "arena-log" };
        let (status, _) = s.public(&format!("/api/zones/{zone_id}/{path}")).await;
        assert_eq!(status, StatusCode::OK);
    }
    let (status, answer) = s.public(&format!("/api/zones/{zone_id}/arenas")).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{answer}");
}

#[tokio::test]
async fn owner_writes_come_only_from_the_site_and_the_zone_s_refusals_reach_the_page() {
    let s = site("owner-writes", true).await;
    let (mut ws, zone_id) = s.linked_zone().await;
    let ops = format!("/api/me/zones/{zone_id}/ops");

    // A write without the site's Origin never reaches the zone; reading the content needs none.
    for op in site_link::OWNER_WRITES {
        let (status, _, body) = s
            .post_raw(&ops, json!({"op": op, "args": {"name": "duel-pit"}}), &[])
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{op}: {body}");
        assert!(body.contains("bad_origin"), "{body}");
    }
    let quiet =
        tokio::time::timeout(std::time::Duration::from_millis(200), next_frame(&mut ws)).await;
    assert!(quiet.is_err(), "nothing was relayed");
    let content = json!({"name": "duel-pit"});
    let app = s.post_raw(&ops, json!({"op": "arena_content", "args": content}), &[]);
    let zone = answer_one(
        &mut ws,
        "arena_content",
        content.clone(),
        Ok(json!({"arena": record("duel-pit", "active")})),
    );
    let ((status, _, body), ()) = tokio::join!(app, zone);
    assert_eq!(status, StatusCode::OK, "{body}");
    // A dry run changes nothing at the zone (zone-link 0.14.0, 0.30.0, 0.41.0), so it needs no
    // Origin either.
    for op in site_link::DRY_RUN_OPS {
        let args = json!({"name": "duel-pit", "dry_run": true});
        let ok = json!({"arena": "duel-pit", "dry_run": true, "changes": [], "refused": []});
        let app = s.post_raw(&ops, json!({"op": op, "args": args}), &[]);
        let zone = answer_one(&mut ws, op, args.clone(), Ok(ok));
        let ((status, _, body), ()) = relayed(async { tokio::join!(app, zone) }).await;
        assert_eq!(status, StatusCode::OK, "{op}: {body}");
    }

    // Each refusal keeps its code, a fitting status and the members the spec gives it.
    let cases = [
        (
            "set_arena_pack",
            json!({"code": "has_scripts", "message": "Owner packs carry no scripts."}),
            StatusCode::UNPROCESSABLE_ENTITY,
            None,
        ),
        (
            "set_arena_pack",
            json!({"code": "not_cosmetic", "message": "Owner packs are art and sound only."}),
            StatusCode::UNPROCESSABLE_ENTITY,
            None,
        ),
        (
            "set_arena_pack",
            json!({"code": "invalid_pack", "message": "The pack is not one.",
                   "check": {"code": "no_manifest", "where": "pack.toml", "message": "Missing."}}),
            StatusCode::UNPROCESSABLE_ENTITY,
            Some((
                "check",
                json!({"code": "no_manifest", "where": "pack.toml",
                                  "message": "Missing."}),
            )),
        ),
        (
            "set_arena_map",
            json!({"code": "invalid_file", "message": "A tile is off the map."}),
            StatusCode::UNPROCESSABLE_ENTITY,
            None,
        ),
        (
            "set_arena_settings",
            json!({"code": "bad_value", "message": "Out of range.",
                   "section": "Misc", "key": "TeamMaxMines"}),
            StatusCode::UNPROCESSABLE_ENTITY,
            Some(("key", json!("TeamMaxMines"))),
        ),
        (
            "add_arena_file",
            json!({"code": "limit_reached", "message": "Ten files at most.", "limit": "files"}),
            StatusCode::CONFLICT,
            Some(("limit", json!("files"))),
        ),
        (
            "set_arena_settings",
            json!({"code": "limit_reached", "message": "Slow down.", "limit": "per_minute"}),
            StatusCode::CONFLICT,
            Some(("limit", json!("per_minute"))),
        ),
        (
            "set_arena_pack",
            json!({"code": "pack_conflict", "message": "The zone has that pack already."}),
            StatusCode::CONFLICT,
            None,
        ),
        (
            "remove_arena_file",
            json!({"code": "no_such_file", "message": "No such file."}),
            StatusCode::NOT_FOUND,
            None,
        ),
        (
            "set_arena_map",
            json!({"code": "source_denied", "message": "Not from there."}),
            StatusCode::UNPROCESSABLE_ENTITY,
            None,
        ),
        (
            "set_arena_map",
            json!({"code": "hash_mismatch", "message": "Not that file."}),
            StatusCode::UNPROCESSABLE_ENTITY,
            None,
        ),
        (
            "set_arena_map",
            json!({"code": "fetch_failed", "message": "It did not come."}),
            StatusCode::BAD_GATEWAY,
            None,
        ),
        // The owner script ops (zone-link 0.27.0): the compiler's first error goes to the page.
        (
            "set_arena_script",
            json!({"code": "compile_failed", "message": "It does not compile.",
                   "errors": [{"line": 3, "message": "'end' expected near <eof>"}]}),
            StatusCode::UNPROCESSABLE_ENTITY,
            Some((
                "errors",
                json!([{"line": 3, "message": "'end' expected near <eof>"}]),
            )),
        ),
        (
            "set_arena_script",
            json!({"code": "too_large", "message": "At most 64 KiB."}),
            StatusCode::PAYLOAD_TOO_LARGE,
            None,
        ),
        (
            "set_arena_script",
            json!({"code": "limit_reached", "message": "Eight scripts at most.",
                   "limit": "scripts"}),
            StatusCode::CONFLICT,
            Some(("limit", json!("scripts"))),
        ),
        (
            "get_arena_script",
            json!({"code": "no_such_script", "message": "No such script."}),
            StatusCode::NOT_FOUND,
            None,
        ),
        // The owner timer ops (zone-link 0.32.0): which timer, and which of its members.
        (
            "set_arena_timers",
            json!({"code": "bad_timer", "message": "That timer breaks the rules.",
                   "index": 1, "field": "seconds"}),
            StatusCode::UNPROCESSABLE_ENTITY,
            Some(("field", json!("seconds"))),
        ),
        (
            "set_arena_timers",
            json!({"code": "bad_timer", "message": "That timer breaks the rules.",
                   "index": 1, "field": "seconds"}),
            StatusCode::UNPROCESSABLE_ENTITY,
            Some(("index", json!(1))),
        ),
        (
            "set_arena_timers",
            json!({"code": "limit_reached", "message": "Eight timers at most.",
                   "limit": "timers"}),
            StatusCode::CONFLICT,
            Some(("limit", json!("timers"))),
        ),
    ];
    for (op, error, status, member) in cases {
        let args = json!({"name": "duel-pit"});
        let app = s.call(Method::POST, &ops, Some(json!({"op": op, "args": args})));
        let zone = answer_one(&mut ws, op, args.clone(), Err(error.clone()));
        let ((got, answer), ()) = tokio::join!(app, zone);
        assert_eq!(got, status, "{op}: {answer}");
        assert_eq!(answer["error"]["code"], "zone_error");
        assert_eq!(answer["error"]["zone_code"], error["code"], "{answer}");
        if let Some((k, v)) = member {
            assert_eq!(answer["error"]["detail"][k], v, "{answer}");
        }
    }
}

/// A script entry as the owner script ops answer it (zone-link 0.27.0).
fn script_entry() -> Value {
    json!({"script": "game", "size": 11, "sha256": SHA, "enabled": true, "state": "running"})
}

/// A timer with all eleven members (zone-link 0.32.0).
fn timer() -> Value {
    json!({"id": "wave", "label": "Next wave", "seconds": 300,
           "place": {"anchor": "tc", "dx": 0, "dy": 40}, "look": "clock", "colour": "#ffcc00",
           "team": null, "start": ["set"], "stop": [], "restart": ["end:wave"],
           "on_end": [{"do": "message", "text": "Here they come."}]})
}

/// A zone pack's entry as `arena_zone_packs` gives it (zone-link 0.41.0), invented.
fn zone_pack_look() -> Value {
    json!({"pack_id": "example.hud", "version": "1.0.0", "sha256": "ab".repeat(32),
           "required": false, "zone": {}, "arena": {"accent": "teal"}, "feature": false,
           "look": {"settings": [], "variants": []}})
}

/// What the control ops answer for duel-pit: its controls (zone-link 0.16.0).
fn controls() -> Value {
    json!({"arena": "duel-pit", "privacy": "invite", "invited": ["rhea"],
           "restart_at": null, "greeting": "Welcome.",
           "timed": [{"text": "Flags at 10.", "every": 600}]})
}

#[tokio::test]
async fn control_ops_come_only_from_the_site_and_their_refusals_reach_the_page() {
    let s = site("control-ops", true).await;
    let (mut ws, zone_id) = s.linked_zone().await;
    let ops = format!("/api/me/zones/{zone_id}/ops");
    let name = json!({"name": "duel-pit"});

    // The four that change an arena need the site's Origin; arena_controls only reads.
    for op in [
        "set_arena_privacy",
        "restart_arena",
        "cancel_restart",
        "set_arena_messages",
    ] {
        let (status, _, body) = s.post_raw(&ops, json!({"op": op, "args": name}), &[]).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{op}: {body}");
        assert!(body.contains("bad_origin"), "{body}");
    }
    // An op the site does not know is refused before the zone hears of it.
    let (status, body) = s
        .call(
            Method::POST,
            &ops,
            Some(json!({"op": "set_arena_weather", "args": name})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["error"]["code"], "unknown_op", "{body}");
    let quiet =
        tokio::time::timeout(std::time::Duration::from_millis(200), next_frame(&mut ws)).await;
    assert!(quiet.is_err(), "nothing was relayed");
    let app = s.post_raw(&ops, json!({"op": "arena_controls", "args": name}), &[]);
    let zone = answer_one(&mut ws, "arena_controls", name.clone(), Ok(controls()));
    let ((status, _, body), ()) = tokio::join!(app, zone);
    assert_eq!(status, StatusCode::OK, "{body}");

    // Each refusal keeps its code, a fitting status, and `limit` and `index` when it has them.
    let cases = [
        (
            "set_arena_privacy",
            "forbidden",
            None,
            None,
            StatusCode::FORBIDDEN,
        ),
        (
            "set_arena_privacy",
            "unknown_player",
            None,
            Some(2),
            StatusCode::CONFLICT,
        ),
        (
            "set_arena_privacy",
            "limit_reached",
            Some("invites"),
            None,
            StatusCode::CONFLICT,
        ),
        (
            "set_arena_privacy",
            "wrong_state",
            None,
            None,
            StatusCode::CONFLICT,
        ),
        (
            "set_arena_messages",
            "limit_reached",
            Some("messages"),
            None,
            StatusCode::CONFLICT,
        ),
        (
            "set_arena_messages",
            "limit_reached",
            Some("message_secs"),
            Some(1),
            StatusCode::CONFLICT,
        ),
        (
            "restart_arena",
            "limit_reached",
            Some("restarts"),
            None,
            StatusCode::CONFLICT,
        ),
        (
            "restart_arena",
            "limit_reached",
            Some("per_minute"),
            None,
            StatusCode::CONFLICT,
        ),
        (
            "restart_arena",
            "bad_time",
            None,
            None,
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "restart_arena",
            "not_running",
            None,
            None,
            StatusCode::CONFLICT,
        ),
        (
            "cancel_restart",
            "no_restart",
            None,
            None,
            StatusCode::CONFLICT,
        ),
        (
            "arena_controls",
            "not_found",
            None,
            None,
            StatusCode::NOT_FOUND,
        ),
    ];
    for (op, code, limit, index, status) in cases {
        let mut error = json!({"code": code, "message": "No."});
        if let Some(l) = limit {
            error["limit"] = json!(l);
        }
        if let Some(i) = index {
            error["index"] = json!(i);
        }
        let app = s.call(Method::POST, &ops, Some(json!({"op": op, "args": name})));
        let zone = answer_one(&mut ws, op, name.clone(), Err(error));
        let ((got, answer), ()) = tokio::join!(app, zone);
        assert_eq!(got, status, "{op} {code}: {answer}");
        assert_eq!(answer["error"]["code"], "zone_error");
        assert_eq!(answer["error"]["zone_code"], code, "{answer}");
        assert_eq!(
            answer["error"]["detail"].get("limit"),
            limit.map(|l| json!(l)).as_ref(),
            "{answer}"
        );
        assert_eq!(
            answer["error"]["detail"].get("index"),
            index.map(|i| json!(i)).as_ref(),
            "{answer}"
        );
    }
}

/// What `list_bots` (and `set_bots`) answers for duel-pit with these bots, all playing.
fn bot_list(names: &[&str]) -> Value {
    let bots: Vec<Value> = names
        .iter()
        .map(|n| {
            json!({"name": n, "ship": 1, "behaviour": "roam", "team": 0, "priority": 5,
                   "state": "playing", "by": "nova"})
        })
        .collect();
    json!({"arena": "duel-pit", "bots": bots, "matches": [{"team": 0, "size": 2}], "max": 8,
           "limits": {"arena": 8, "zone": 32, "player": null}, "zone_bots": names.len(),
           "your_bots": names.len()})
}

#[tokio::test]
async fn set_bots_comes_only_from_the_site_and_each_bot_refusal_reaches_the_page() {
    let s = site("bot-ops", true).await;
    let (mut ws, zone_id) = s.linked_zone().await;
    let ops = format!("/api/me/zones/{zone_id}/ops");
    let args = json!({"name": "duel-pit", "changes": [{"do": "remove_all"}]});

    // set_bots changes an arena, so it needs the site's Origin; list_bots only reads.
    let (status, _, body) = s
        .post_raw(&ops, json!({"op": "set_bots", "args": args}), &[])
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.contains("bad_origin"), "{body}");
    let quiet =
        tokio::time::timeout(std::time::Duration::from_millis(200), next_frame(&mut ws)).await;
    assert!(quiet.is_err(), "nothing was relayed");
    let list = json!({"name": "duel-pit"});
    let app = s.post_raw(&ops, json!({"op": "list_bots", "args": list}), &[]);
    let zone = answer_one(&mut ws, "list_bots", list.clone(), Ok(bot_list(&["Heron"])));
    let ((status, _, body), ()) = tokio::join!(app, zone);
    assert_eq!(status, StatusCode::OK, "{body}");

    // Each refusal keeps its code, a fitting status, and `limit` and `index` when it has them.
    let cases = [
        ("forbidden", None, None, StatusCode::FORBIDDEN),
        ("not_found", None, None, StatusCode::NOT_FOUND),
        ("not_running", None, None, StatusCode::CONFLICT),
        ("bots_off", None, Some(0), StatusCode::CONFLICT),
        ("bad_team", None, Some(1), StatusCode::UNPROCESSABLE_ENTITY),
        (
            "no_such_region",
            None,
            Some(0),
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        ("no_such_bot", None, Some(2), StatusCode::NOT_FOUND),
        ("name_refused", None, Some(0), StatusCode::CONFLICT),
        ("name_taken", None, Some(3), StatusCode::CONFLICT),
        (
            "limit_reached",
            Some("per_minute"),
            None,
            StatusCode::CONFLICT,
        ),
        ("limit_reached", Some("bots"), Some(0), StatusCode::CONFLICT),
        (
            "limit_reached",
            Some("bots_per_player"),
            Some(1),
            StatusCode::CONFLICT,
        ),
        (
            "limit_reached",
            Some("matches"),
            Some(7),
            StatusCode::CONFLICT,
        ),
        ("bad_request", None, None, StatusCode::BAD_REQUEST),
    ];
    for (code, limit, index, status) in cases {
        let mut error = json!({"code": code, "message": "No."});
        if let Some(l) = limit {
            error["limit"] = json!(l);
        }
        if let Some(i) = index {
            error["index"] = json!(i);
        }
        let app = s.call(
            Method::POST,
            &ops,
            Some(json!({"op": "set_bots", "args": args})),
        );
        let zone = answer_one(&mut ws, "set_bots", args.clone(), Err(error));
        let ((got, answer), ()) = tokio::join!(app, zone);
        assert_eq!(got, status, "{code}: {answer}");
        assert_eq!(answer["error"]["code"], "zone_error");
        assert_eq!(answer["error"]["zone_code"], code, "{answer}");
        assert_eq!(
            answer["error"]["detail"].get("limit"),
            limit.map(|l| json!(l)).as_ref(),
            "{answer}"
        );
        assert_eq!(
            answer["error"]["detail"].get("index"),
            index.map(|i| json!(i)).as_ref(),
            "{answer}"
        );
    }
}

#[tokio::test]
async fn owner_writes_are_limited_per_account_and_zone_apart_from_staff_ops() {
    let s = site("owner-write-limit", true).await;
    let (mut ws, zone_id) = s.linked_zone().await;
    let ops = format!("/api/me/zones/{zone_id}/ops");
    let burst = Scope::OwnerWrites.default_limit().burst;
    let args = json!({"name": "duel-pit", "file": "walls.lvz"});
    for _ in 0..burst {
        let app = s.call(
            Method::POST,
            &ops,
            Some(json!({"op": "remove_arena_file", "args": args})),
        );
        let zone = answer_one(
            &mut ws,
            "remove_arena_file",
            args.clone(),
            Err(json!({"code": "no_such_file", "message": "No."})),
        );
        let ((status, _), ()) = tokio::join!(app, zone);
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
    let (status, answer) = s
        .call(
            Method::POST,
            &ops,
            Some(json!({"op": "remove_arena_file", "args": args})),
        )
        .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{answer}");
    assert_eq!(answer["error"]["code"], "rate_limited");
    // set_bots counts with the owner writes, as the zone's WritesPerMinute counts it.
    let (status, answer) = s
        .call(
            Method::POST,
            &ops,
            Some(json!({"op": "set_bots", "args": {"name": "duel-pit",
                "changes": [{"do": "remove_all"}]}})),
        )
        .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{answer}");
    // So does add_arena_comod (zone-link 0.10.0); remove_arena_comod, which the zone never
    // limits, counts with the staff ops instead.
    let comod = json!({"name": "duel-pit", "player": "rhea"});
    let (status, answer) = s
        .call(
            Method::POST,
            &ops,
            Some(json!({"op": "add_arena_comod", "args": comod})),
        )
        .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{answer}");
    let app = s.call(
        Method::POST,
        &ops,
        Some(json!({"op": "remove_arena_comod", "args": comod})),
    );
    let zone = answer_one(
        &mut ws,
        "remove_arena_comod",
        comod.clone(),
        Ok(json!({"arena": record("duel-pit", "active")})),
    );
    let ((status, _), ()) = tokio::join!(app, zone);
    assert_eq!(status, StatusCode::OK);
    // The owner feature ops count with the owner writes too (zone-link 0.5.0).
    for (op, args) in [
        (
            "set_arena_feature_settings",
            json!({"name": "duel-pit", "id": "example.round-mode", "settings": {"A": "1"}}),
        ),
        (
            "remove_arena_feature",
            json!({"name": "duel-pit", "id": "example.round-mode"}),
        ),
    ] {
        let (status, answer) = s
            .call(Method::POST, &ops, Some(json!({"op": op, "args": args})))
            .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{op}: {answer}");
    }
    // The control ops that change an arena count with them too (zone-link 0.16.0);
    // arena_controls only reads, and is not counted.
    for op in [
        "set_arena_privacy",
        "restart_arena",
        "cancel_restart",
        "set_arena_messages",
    ] {
        let (status, answer) = s
            .call(
                Method::POST,
                &ops,
                Some(json!({"op": op, "args": {"name": "duel-pit"}})),
            )
            .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{op}: {answer}");
    }
    let name = json!({"name": "duel-pit"});
    let app = s.call(
        Method::POST,
        &ops,
        Some(json!({"op": "arena_controls", "args": name})),
    );
    let zone = answer_one(&mut ws, "arena_controls", name.clone(), Ok(controls()));
    let ((status, _), ()) = tokio::join!(app, zone);
    assert_eq!(status, StatusCode::OK);
    // So do the owner script ops that change something (zone-link 0.27.0) and set_arena_timers
    // (0.32.0); the ones that read are not counted.
    for op in [
        "set_arena_script",
        "remove_arena_script",
        "set_arena_script_enabled",
        "wipe_arena_script_data",
        "set_arena_timers",
    ] {
        let (status, answer) = s
            .call(Method::POST, &ops, Some(json!({"op": op, "args": name})))
            .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{op}: {answer}");
    }
    for (op, ok) in [
        (
            "list_arena_scripts",
            json!({"arena": "duel-pit", "scripts": [], "store_bytes": 0, "store_max": 65536}),
        ),
        (
            "get_arena_script",
            json!({"arena": "duel-pit", "script": script_entry(), "source": ""}),
        ),
        (
            "arena_script_log",
            json!({"arena": "duel-pit", "lines": []}),
        ),
        (
            "get_arena_timers",
            json!({"arena": "duel-pit", "timers": []}),
        ),
    ] {
        let app = s.call(Method::POST, &ops, Some(json!({"op": op, "args": name})));
        let zone = answer_one(&mut ws, op, name.clone(), Ok(ok));
        let ((status, answer), ()) = tokio::join!(app, zone);
        assert_eq!(status, StatusCode::OK, "{op}: {answer}");
    }
    // set_arena_zone_pack counts with them (zone-link 0.41.0); arena_zone_packs only reads.
    let look =
        json!({"name": "duel-pit", "pack_id": "example.hud", "settings": {"accent": "teal"}});
    let (status, answer) = s
        .call(
            Method::POST,
            &ops,
            Some(json!({"op": "set_arena_zone_pack", "args": look})),
        )
        .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{answer}");
    let packs = json!({"arena": "duel-pit", "packs": [zone_pack_look()]});
    let app = s.call(
        Method::POST,
        &ops,
        Some(json!({"op": "arena_zone_packs", "args": name})),
    );
    let zone = answer_one(&mut ws, "arena_zone_packs", name.clone(), Ok(packs));
    let ((status, answer), ()) = relayed(async { tokio::join!(app, zone) }).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    // A dry run changes, counts and logs nothing at the zone (zone-link 0.14.0, 0.30.0,
    // 0.41.0), so it is relayed as a read, even with the owner writes used up.
    for (op, mut args) in [
        (
            "set_arena_settings",
            json!({"name": "duel-pit", "settings": []}),
        ),
        (
            "set_arena_feature_settings",
            json!({"name": "duel-pit", "id": "example.round-mode", "settings": {"A": "1"}}),
        ),
        ("set_arena_zone_pack", look.clone()),
    ] {
        args["dry_run"] = json!(true);
        let ok = json!({"arena": "duel-pit", "dry_run": true, "changes": [], "refused": []});
        let app = s.call(Method::POST, &ops, Some(json!({"op": op, "args": args})));
        let zone = answer_one(&mut ws, op, args.clone(), Ok(ok));
        let ((status, answer), ()) = relayed(async { tokio::join!(app, zone) }).await;
        assert_eq!(status, StatusCode::OK, "{op}: {answer}");
    }
    // Staff ops have their own bucket.
    let approve = json!({"name": "duel-pit"});
    let app = s.call(
        Method::POST,
        &ops,
        Some(json!({"op": "approve_arena", "args": approve})),
    );
    let zone = answer_one(
        &mut ws,
        "approve_arena",
        approve.clone(),
        Ok(json!({"arena": record("duel-pit", "active")})),
    );
    let ((status, _), ()) = tokio::join!(app, zone);
    assert_eq!(status, StatusCode::OK);
}

fn with_record(f: Frame, pitch: &str) -> Frame {
    let Frame::ArenaEvent { event, .. } = f else {
        unreachable!()
    };
    let mut r = record(event["arena"].as_str().expect("arena"), "active");
    r["pitch"] = json!(pitch);
    Frame::ArenaEvent {
        event,
        record: r.as_object().cloned(),
    }
}

fn changed(seq: u64, change: Value) -> Frame {
    let Value::Object(event) = json!({"seq": seq, "at": 1_800_000_000 + seq, "arena": "duel-pit",
        "kind": "changed", "owner": "nova", "by": "nova", "reason": null, "change": change})
    else {
        unreachable!()
    };
    Frame::ArenaEvent {
        event,
        record: None,
    }
}

#[tokio::test]
async fn records_carry_the_pitch_and_changes_are_logged_as_their_summary_only() {
    let s = site("arena-records", true).await;
    let (mut ws, zone_id) = s.linked_zone().await;
    for f in [
        event(1, "duel-pit", "requested", None),
        with_record(event(2, "duel-pit", "approved", None), "From the record."),
        changed(
            3,
            json!({"what": "settings", "settings": [
                {"section": "Misc", "key": "TeamMaxMines", "value": "4", "extra": "dropped"}],
                "note": "not in the spec"}),
        ),
        changed(
            4,
            json!({"what": "map", "name": "pit.lvl", "size": 1024, "sha256": SHA,
                   "url": "https://files.example.org/u/secret.lvl"}),
        ),
        changed(5, json!({"what": "pack", "pack": null})),
        changed(6, json!({"what": "file_removed", "name": "x".repeat(500)})),
        changed(
            7,
            json!({"what": "bots", "added": ["Kestrel", "x".repeat(21), 7], "removed": [],
                   "set": ["Heron"], "matches": [{"team": 0, "size": 2}, {"team": 10000, "size": 1}],
                   "note": "not in the spec"}),
        ),
        // A kind the site does not know (zone-link 0.6.0 keeps `what` open): kept, as its kind.
        changed(8, json!({"what": "weather", "rain": "not in the spec"})),
        // The control ops (zone-link 0.16.0): counts and flags, never names or text.
        changed(
            9,
            json!({"what": "privacy", "privacy": "invite", "invited": 3,
                   "names": ["secret"]}),
        ),
        changed(10, json!({"what": "restart", "at": 1_800_000_600_u64})),
        changed(11, json!({"what": "restart", "at": null})),
        changed(
            12,
            json!({"what": "messages", "greeting": true, "timed": 2, "text": "secret"}),
        ),
        // The owner scripts (zone-link 0.27.0): the script and its hash, never its source.
        changed(
            13,
            json!({"what": "script", "script": "game", "sha256": SHA, "enabled": true,
                   "source": "secret"}),
        ),
        changed(
            14,
            json!({"what": "script", "script": "Not A Name!", "sha256": null,
                   "enabled": false}),
        ),
        changed(15, json!({"what": "script_data", "bytes": "secret"})),
        // The owner timers (zone-link 0.32.0): how many, never their text.
        changed(
            16,
            json!({"what": "timers", "timers": 3, "labels": ["secret"]}),
        ),
    ] {
        send(&mut ws, f).await;
    }
    // A record in an answer does not overrule the zone's own once the zone sends them.
    let ops = format!("/api/me/zones/{zone_id}/ops");
    let args = json!({"name": "duel-pit"});
    let app = s.call(
        Method::POST,
        &ops,
        Some(json!({"op": "arena_status", "args": args})),
    );
    let mut old = record("duel-pit", "active");
    old["pitch"] = json!("From an answer.");
    let zone = answer_one(
        &mut ws,
        "arena_status",
        args.clone(),
        Ok(json!({"arena": old})),
    );
    let ((status, _), ()) = tokio::join!(app, zone);
    assert_eq!(status, StatusCode::OK);

    // Invite only since event 9: the public lists leave it out until it is open again.
    let (_, list) = s.public(&format!("/api/zones/{zone_id}/arenas")).await;
    assert_eq!(list["arenas"], json!([]), "{list}");
    let (_, dir) = s.public("/api/arenas").await;
    assert_eq!(dir["arenas"], json!([]), "{dir}");
    // Its owner, signed in, still sees it; that answer is private to the session.
    let mut req = Request::builder()
        .uri("/api/arenas")
        .header(header::COOKIE, format!("{COOKIE}={}", s.session))
        .body(Body::empty())
        .expect("request");
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([192, 0, 2, 7], 40000))));
    let res = s.app.clone().oneshot(req).await.expect("response");
    let cache = res.headers()[header::CACHE_CONTROL]
        .to_str()
        .expect("cc")
        .to_owned();
    let vary = res.headers()[header::VARY]
        .to_str()
        .expect("vary")
        .to_owned();
    let bytes = res.into_body().collect().await.expect("body").to_bytes();
    let own: Value = serde_json::from_slice(&bytes).expect("json");
    assert_eq!(own["arenas"][0]["arena"], "duel-pit", "{own}");
    assert!(cache.starts_with("private"), "{cache}");
    assert_eq!(vary, "Cookie");
    let (_, headers, _) = s.public_full("/api/arenas", None).await;
    assert!(
        headers[header::CACHE_CONTROL]
            .to_str()
            .expect("cc")
            .starts_with("public")
    );
    assert_eq!(headers[header::VARY], "Cookie");
    // A cookie whose session is gone gets the public answer, not an error.
    let mut req = Request::builder()
        .uri("/api/arenas")
        .header(header::COOKIE, format!("{COOKIE}=no-such-session"))
        .body(Body::empty())
        .expect("request");
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([192, 0, 2, 7], 40000))));
    let res = s.app.clone().oneshot(req).await.expect("response");
    assert_eq!(res.status(), StatusCode::OK);
    assert!(
        res.headers()[header::CACHE_CONTROL]
            .to_str()
            .expect("cc")
            .starts_with("public")
    );
    let bytes = res.into_body().collect().await.expect("body").to_bytes();
    let anon: Value = serde_json::from_slice(&bytes).expect("json");
    assert_eq!(anon["arenas"], json!([]), "{anon}");
    send(
        &mut ws,
        changed(
            17,
            json!({"what": "privacy", "privacy": "open", "invited": 3}),
        ),
    )
    .await;
    settle(&s, &mut ws, &zone_id).await;
    let (_, list) = s.public(&format!("/api/zones/{zone_id}/arenas")).await;
    assert_eq!(list["arenas"][0]["pitch"], "From the record.", "{list}");
    let (_, dir) = s.public("/api/arenas").await;
    assert_eq!(dir["arenas"][0]["arena"], "duel-pit", "{dir}");

    let (_, log) = s.public(&format!("/api/zones/{zone_id}/arena-log")).await;
    let events = log["events"].as_array().expect("events");
    assert_eq!(events.len(), 17, "{log}");
    assert_eq!(
        events[0].get("change"),
        None,
        "only changed events have one"
    );
    assert_eq!(
        events[2]["change"],
        json!({"what": "settings", "settings": [
            {"section": "Misc", "key": "TeamMaxMines", "value": "4"}]})
    );
    assert_eq!(
        events[3]["change"],
        json!({"what": "map", "name": "pit.lvl", "size": 1024, "sha256": SHA})
    );
    assert_eq!(events[4]["change"], json!({"what": "pack", "pack": null}));
    assert_eq!(
        events[5]["change"]["name"]
            .as_str()
            .map(|n| n.chars().count()),
        Some(64),
        "cut to size"
    );
    assert_eq!(
        events[6]["change"],
        json!({"what": "bots", "added": ["Kestrel"], "removed": [], "set": ["Heron"],
               "matches": [{"team": 0, "size": 2}]})
    );
    assert_eq!(events[7]["change"], json!({"what": "weather"}));
    assert_eq!(
        events[8]["change"],
        json!({"what": "privacy", "privacy": "invite", "invited": 3})
    );
    assert_eq!(
        events[9]["change"],
        json!({"what": "restart", "at": 1_800_000_600_u64})
    );
    assert_eq!(events[10]["change"], json!({"what": "restart", "at": null}));
    assert_eq!(
        events[11]["change"],
        json!({"what": "messages", "greeting": true, "timed": 2})
    );
    assert_eq!(
        events[12]["change"],
        json!({"what": "script", "script": "game", "sha256": SHA, "enabled": true})
    );
    assert_eq!(
        events[13]["change"],
        json!({"what": "script", "sha256": null, "enabled": false}),
        "a name that is not a script name is left out"
    );
    assert_eq!(events[14]["change"], json!({"what": "script_data"}));
    assert_eq!(events[15]["change"], json!({"what": "timers", "timers": 3}));
    let text = log.to_string();
    for gone in ["extra", "not in the spec", "secret", "url"] {
        assert!(!text.contains(gone), "{gone} in {text}");
    }
}

/// Waits until the site has handled every frame sent before: an answer comes after them.
async fn settle(s: &Site, ws: &mut Ws, zone_id: &str) {
    relay(s, ws, zone_id, "list_my_arenas", json!({"arenas": []})).await;
}

/// Relays `op` with no arguments for the account, the zone answering `ok`.
async fn relay(s: &Site, ws: &mut Ws, zone_id: &str, op: &str, ok: Value) {
    let ops = format!("/api/me/zones/{zone_id}/ops");
    let app = s.call(Method::POST, &ops, Some(json!({"op": op, "args": {}})));
    let zone = answer_one(ws, op, json!({}), Ok(ok));
    let ((status, body), ()) = tokio::join!(app, zone);
    assert_eq!(status, StatusCode::OK, "{op}: {body}");
}

#[tokio::test]
async fn the_arena_directory_lists_active_arenas_with_what_zones_said_and_nothing_private() {
    let s = site("directory", true).await;
    let (mut ws, zone_id) = s.linked_zone().await;
    // The events below are in the site's past: a later one would count as now.
    s.clock.advance(100);
    for f in [
        event(1, "duel-pit", "requested", None),
        event(2, "duel-pit", "approved", None),
        event(3, "duel-pit", "created", None),
        event(4, "racing", "requested", None),
        event(5, "flagwar", "requested", None),
        event(6, "flagwar", "created", None),
        event(7, "flagwar", "suspended", Some("Offensive map.")),
    ] {
        send(&mut ws, f).await;
    }
    settle(&s, &mut ws, &zone_id).await;
    let (status, before) = s.public("/api/arenas").await;
    assert_eq!(status, StatusCode::OK, "{before}");
    assert_eq!(
        before["arenas"][0]["zone"],
        json!({"id": zone_id, "name": null})
    );
    assert_eq!(before["arenas"][0]["players"], Value::Null);

    // What the zone says of itself in answers the site relays is kept for the directory.
    relay(
        &s,
        &mut ws,
        &zone_id,
        "zone_info",
        json!({"name": "Vega Station", "software": "x", "protocol": 1,
        "ops": [], "scopes": ["read", "arenas"], "players": 4}),
    )
    .await;
    relay(
        &s,
        &mut ws,
        &zone_id,
        "list_arenas",
        json!({"arenas": [
        {"name": "duel-pit", "live": true, "players": 2, "may_edit": false, "map": null}]}),
    )
    .await;

    let (status, headers, text) = s.public_full("/api/arenas", None).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let list: Value = serde_json::from_str(&text).expect("json");
    assert_eq!(
        list,
        json!({"arenas": [{"zone": {"id": zone_id, "name": "Vega Station"}, "arena": "duel-pit",
            "owner": "nova", "pitch": null, "created_at": 1_800_000_003, "changed_at": 1_800_000_003,
            "players": 2, "join": null}], "next": null}),
        "requested and suspended arenas are not listed"
    );
    for private in [
        "example.org",
        "Nova\"",
        "binding",
        "account",
        "192.0.2",
        "files.",
        "secret",
        "email",
    ] {
        assert!(!text.contains(private), "{private} in {text}");
    }

    // Cached for a minute, with an ETag a revalidation matches.
    assert_eq!(headers[header::CACHE_CONTROL], "public, max-age=60");
    let etag = headers[header::ETAG].to_str().expect("etag").to_owned();
    assert!(
        etag.starts_with('"') && etag.ends_with('"') && etag.len() == 34,
        "{etag}"
    );
    let (status, h2, body) = s.public_full("/api/arenas", Some(&etag)).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert!(body.is_empty());
    assert_eq!(h2[header::ETAG], etag.as_str());
    let (status, ..) = s
        .public_full("/api/arenas", Some(&format!("\"x\", W/{etag}")))
        .await;
    assert_eq!(
        status,
        StatusCode::NOT_MODIFIED,
        "a weak tag in a list matches too"
    );
    let (status, ..) = s.public_full("/api/arenas", Some("\"other\"")).await;
    assert_eq!(status, StatusCode::OK);
    send(&mut ws, event(8, "flagwar", "revived", None)).await;
    settle(&s, &mut ws, &zone_id).await;
    let (status, h3, _) = s.public_full("/api/arenas", Some(&etag)).await;
    assert_eq!(status, StatusCode::OK, "a change is a new page");
    assert_ne!(h3[header::ETAG], etag.as_str());

    // zone-link 0.7.0: a valid play_url in zone_info gives each arena a join link; one that breaks
    // the spec's rules, or none at all, clears it.
    let info = |play_url: &Value| {
        let mut i = json!({"name": "Vega Station", "software": "x", "protocol": 1,
            "ops": [], "scopes": ["read", "arenas"], "players": 4});
        if !play_url.is_null() {
            i["play_url"] = play_url.clone();
        }
        i
    };
    for (play_url, want) in [
        (
            json!("https://play.example.org/vega"),
            json!("https://play.example.org/vega?arena=duel-pit"),
        ),
        (
            json!("https://play.example.org/p?zone=vega"),
            json!("https://play.example.org/p?zone=vega&arena=duel-pit"),
        ),
        (json!("http://play.example.org/vega"), Value::Null),
        (json!("https://user:pw@play.example.org/vega"), Value::Null),
        (json!("https://play.example.org/vega#top"), Value::Null),
        (json!(443), Value::Null),
        (
            json!("https://play.example.org/vega"),
            json!("https://play.example.org/vega?arena=duel-pit"),
        ),
        (Value::Null, Value::Null),
    ] {
        relay(&s, &mut ws, &zone_id, "zone_info", info(&play_url)).await;
        let (_, list) = s.public("/api/arenas").await;
        let duel = list["arenas"]
            .as_array()
            .expect("list")
            .iter()
            .find(|a| a["arena"] == "duel-pit")
            .cloned()
            .expect("duel-pit listed");
        assert_eq!(duel["join"], want, "{play_url}: {list}");
    }
}

#[tokio::test]
async fn the_arena_directory_filters_searches_pages_and_refuses_bad_queries() {
    let s = site("directory-query", true).await;
    let (mut ws, zone_id) = s.linked_zone().await;
    s.clock.advance(100);
    for (i, name) in ["alpha", "bravo", "charlie"].into_iter().enumerate() {
        let seq = i as u64 * 2 + 1;
        send(&mut ws, event(seq, name, "requested", None)).await;
        send(&mut ws, event(seq + 1, name, "created", None)).await;
    }
    settle(&s, &mut ws, &zone_id).await;
    let names = |v: &Value| -> Vec<String> {
        v["arenas"]
            .as_array()
            .expect("list")
            .iter()
            .map(|e| e["arena"].as_str().expect("name").to_owned())
            .collect()
    };
    let (_, all) = s.public("/api/arenas").await;
    assert_eq!(names(&all), ["charlie", "bravo", "alpha"]);
    let (_, one) = s.public(&format!("/api/arenas?zone={zone_id}&q=BRA")).await;
    assert_eq!(names(&one), ["bravo"]);
    let (_, none) = s.public("/api/arenas?zone=other-zone").await;
    assert_eq!(names(&none), Vec::<String>::new());
    let (_, exact) = s
        .public(&format!("/api/arenas?zone={zone_id}&name=Bravo"))
        .await;
    assert_eq!(
        names(&exact),
        ["bravo"],
        "one arena by its exact name, any case"
    );
    let (_, part) = s.public("/api/arenas?name=brav").await;
    assert_eq!(
        names(&part),
        Vec::<String>::new(),
        "part of a name is not the name"
    );

    let (_, p1) = s.public("/api/arenas?limit=2").await;
    assert_eq!(names(&p1), ["charlie", "bravo"]);
    let next = p1["next"].as_str().expect("next").to_owned();
    let (_, p2) = s.public(&format!("/api/arenas?limit=2&after={next}")).await;
    assert_eq!(names(&p2), ["alpha"]);
    assert_eq!(p2["next"], Value::Null);

    let long = "x".repeat(site_link::SEARCH_MAX + 1);
    for bad in [
        "/api/arenas?zone=no%20such".to_owned(),
        format!("/api/arenas?q={long}"),
        "/api/arenas?q=a%0Ab".to_owned(),
        "/api/arenas?after=yesterday".to_owned(),
        "/api/arenas?limit=0".to_owned(),
        "/api/arenas?limit=101".to_owned(),
        "/api/arenas?limit=lots".to_owned(),
        "/api/arenas?owner=ab".to_owned(),
        "/api/arenas?owner=a%0Abc".to_owned(),
        format!("/api/arenas?owner={}", "x".repeat(20)),
        "/api/arenas?sort=new".to_owned(),
        "/api/arenas?name=".to_owned(),
        format!("/api/arenas?name={long}"),
        "/api/arenas?name=a%0Ab".to_owned(),
    ] {
        let (status, body) = s.public(&bad).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}: {body}");
    }
    let (status, _) = s
        .public(&format!(
            "/api/arenas?q={}",
            "x".repeat(site_link::SEARCH_MAX)
        ))
        .await;
    assert_eq!(status, StatusCode::OK, "the longest search is fine");
}

/// An arena event like [`event`]'s, for an arena that zone player `owner` owns.
fn owned_event(seq: u64, arena: &str, kind: &str, owner: &str) -> Frame {
    let Frame::ArenaEvent { mut event, record } = event(seq, arena, kind, None) else {
        unreachable!()
    };
    event.insert("owner".into(), json!(owner));
    event.insert("by".into(), json!(owner));
    Frame::ArenaEvent { event, record }
}

#[tokio::test]
async fn the_arena_directory_keeps_one_pilots_arenas_by_their_binding() {
    let s = site("directory-owner", true).await;
    // The claim binds zone player Nova to the account holding the pilot name Nova.
    let (mut ws, zone_id) = s.linked_zone().await;
    s.clock.advance(100);
    let mut seq = 0;
    for (arena, owner) in [
        ("alpha", "nova"),
        ("vega-den", "vega"),
        ("rhea-den", "rhea"),
    ] {
        for kind in ["requested", "created"] {
            seq += 1;
            send(&mut ws, owned_event(seq, arena, kind, owner)).await;
        }
    }
    settle(&s, &mut ws, &zone_id).await;
    let names = |v: &Value| -> Vec<String> {
        v["arenas"]
            .as_array()
            .expect("list")
            .iter()
            .map(|e| e["arena"].as_str().expect("name").to_owned())
            .collect()
    };
    let (_, all) = s.public("/api/arenas").await;
    assert_eq!(names(&all).len(), 3);
    for q in ["owner=Nova", "owner=NOVA", "owner=%20nova%20"] {
        let (status, mine) = s.public(&format!("/api/arenas?{q}")).await;
        assert_eq!(status, StatusCode::OK, "{q}: {mine}");
        assert_eq!(names(&mine), ["alpha"], "{q}");
    }
    let (_, vega) = s.public("/api/arenas?owner=Vega").await;
    assert_eq!(
        names(&vega),
        Vec::<String>::new(),
        "the zone's Vega is not bound to the pilot Vega's account"
    );
    let (_, rhea) = s.public("/api/arenas?owner=rhea").await;
    assert_eq!(
        names(&rhea),
        Vec::<String>::new(),
        "no pilot holds that name"
    );

    // The bound account's other names don't count: the zone's star is not bound as Star.
    let now = 1_800_000_100;
    let clock = Arc::new(ManualClock::at(now));
    let accounts = Accounts::open(
        &s.dir.join("site.db"),
        ORIGIN,
        clock.clone(),
        Arc::new(MemoryMailer::new()),
    )
    .expect("the site's accounts");
    seq += 1;
    send(&mut ws, owned_event(seq, "star-den", "requested", "star")).await;
    seq += 1;
    send(&mut ws, owned_event(seq, "star-den", "created", "star")).await;
    settle(&s, &mut ws, &zone_id).await;
    accounts
        .add_name(&s.session, "Star")
        .expect("a second name");
    let (_, star) = s.public("/api/arenas?owner=Star").await;
    assert_eq!(names(&star), Vec::<String>::new(), "not bound as Star");
    let (_, nova) = s.public("/api/arenas?owner=Nova").await;
    assert_eq!(names(&nova), ["alpha"]);

    // A name that changes hands leaves its old holder's binding behind.
    accounts.release_name(&s.session, "Nova").expect("release");
    clock.advance((site_accounts::NAME_HOLD_DAYS + 1) * 86_400);
    let vega = accounts.sign_in("Vega", "battery staple").expect("sign in");
    accounts.add_name(&vega.token, "Nova").expect("taken again");
    let (_, nova) = s.public("/api/arenas?owner=Nova").await;
    assert_eq!(
        names(&nova),
        Vec::<String>::new(),
        "the new holder of Nova is not bound in the zone"
    );
}

#[tokio::test]
async fn the_arena_directory_shares_the_public_arena_pages_limit() {
    let s = site("directory-limit", true).await;
    let (_ws, zone_id) = s.linked_zone().await;
    let burst = Scope::PublicArenas.default_limit().burst;
    for i in 0..burst {
        let path = if i % 2 == 0 {
            "/api/arenas".to_owned()
        } else {
            format!("/api/zones/{zone_id}/arenas")
        };
        let (status, _) = s.public(&path).await;
        assert_eq!(status, StatusCode::OK);
    }
    let (status, answer) = s.public("/api/arenas").await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{answer}");
}

/// `record` with these co-moderators (zone-link 0.10.0).
fn with_comods(mut r: Value, comods: &[&str]) -> Value {
    r["comods"] = json!(comods);
    r
}

#[tokio::test]
async fn comod_ops_come_only_from_the_site_and_their_refusals_reach_the_page() {
    let s = site("comod-ops", true).await;
    let (mut ws, zone_id) = s.linked_zone().await;
    let ops = format!("/api/me/zones/{zone_id}/ops");
    let args = json!({"name": "duel-pit", "player": "rhea"});

    // Both change an arena's record, so both need the site's Origin.
    for op in site_link::COMOD_OPS {
        let (status, _, body) = s.post_raw(&ops, json!({"op": op, "args": args}), &[]).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{op}: {body}");
        assert!(body.contains("bad_origin"), "{body}");
    }
    let quiet =
        tokio::time::timeout(std::time::Duration::from_millis(200), next_frame(&mut ws)).await;
    assert!(quiet.is_err(), "nothing was relayed");

    // Each refusal keeps its code, a fitting status, and `limit` when it has one.
    let cases = [
        ("add_arena_comod", "forbidden", None, StatusCode::FORBIDDEN),
        ("add_arena_comod", "not_found", None, StatusCode::NOT_FOUND),
        ("add_arena_comod", "wrong_state", None, StatusCode::CONFLICT),
        (
            "add_arena_comod",
            "unknown_player",
            None,
            StatusCode::CONFLICT,
        ),
        (
            "add_arena_comod",
            "limit_reached",
            Some("comods"),
            StatusCode::CONFLICT,
        ),
        (
            "add_arena_comod",
            "limit_reached",
            Some("per_minute"),
            StatusCode::CONFLICT,
        ),
        (
            "remove_arena_comod",
            "not_comod",
            None,
            StatusCode::NOT_FOUND,
        ),
        (
            "remove_arena_comod",
            "forbidden",
            None,
            StatusCode::FORBIDDEN,
        ),
        (
            "remove_arena_comod",
            "wrong_state",
            None,
            StatusCode::CONFLICT,
        ),
    ];
    for (op, code, limit, status) in cases {
        let mut error = json!({"code": code, "message": "No."});
        if let Some(l) = limit {
            error["limit"] = json!(l);
        }
        let app = s.call(Method::POST, &ops, Some(json!({"op": op, "args": args})));
        let zone = answer_one(&mut ws, op, args.clone(), Err(error));
        let ((got, answer), ()) = tokio::join!(app, zone);
        assert_eq!(got, status, "{op} {code}: {answer}");
        assert_eq!(answer["error"]["code"], "zone_error");
        assert_eq!(answer["error"]["zone_code"], code, "{answer}");
        assert_eq!(
            answer["error"]["detail"].get("limit"),
            limit.map(|l| json!(l)).as_ref(),
            "{answer}"
        );
    }
}

/// An event of `kind` for duel-pit, with the arena's record as it is after it, with `comods`.
fn comod_event(seq: u64, kind: &str, change: Option<Value>, comods: &[&str]) -> Frame {
    let mut e = json!({"seq": seq, "at": 1_800_000_000 + seq, "arena": "duel-pit",
        "kind": kind, "owner": "nova", "by": "nova", "reason": null});
    if let Some(c) = change {
        e["change"] = c;
    }
    let mut r = record("duel-pit", "active");
    if !comods.is_empty() {
        r = with_comods(r, comods);
    }
    Frame::ArenaEvent {
        event: e.as_object().cloned().expect("event"),
        record: r.as_object().cloned(),
    }
}

#[tokio::test]
async fn an_arena_s_comods_are_kept_from_its_records_and_logged_as_changes() {
    let s = site("comod-records", true).await;
    let (mut ws, zone_id) = s.linked_zone().await;
    for f in [
        comod_event(1, "requested", None, &[]),
        comod_event(2, "approved", None, &[]),
        comod_event(
            3,
            "changed",
            Some(json!({"what": "comods", "added": "rhea", "note": "not in the spec"})),
            &["rhea"],
        ),
        comod_event(
            4,
            "changed",
            Some(json!({"what": "comods", "added": "orion"})),
            &["rhea", "orion"],
        ),
    ] {
        send(&mut ws, f).await;
    }
    settle(&s, &mut ws, &zone_id).await;
    let (_, list) = s.public(&format!("/api/zones/{zone_id}/arenas")).await;
    assert_eq!(
        list["arenas"][0]["comods"],
        json!(["rhea", "orion"]),
        "{list}"
    );

    // A co-moderator steps down: the record says who is left.
    send(
        &mut ws,
        comod_event(
            5,
            "changed",
            Some(json!({"what": "comods", "removed": "rhea"})),
            &["orion"],
        ),
    )
    .await;
    settle(&s, &mut ws, &zone_id).await;
    let (_, list) = s.public(&format!("/api/zones/{zone_id}/arenas")).await;
    assert_eq!(list["arenas"][0]["comods"], json!(["orion"]), "{list}");

    // A transfer removes them all; the record has none.
    send(&mut ws, comod_event(6, "transferred", None, &[])).await;
    settle(&s, &mut ws, &zone_id).await;
    let (_, list) = s.public(&format!("/api/zones/{zone_id}/arenas")).await;
    assert_eq!(list["arenas"][0]["comods"], json!([]), "{list}");

    let (_, log) = s.public(&format!("/api/zones/{zone_id}/arena-log")).await;
    let events = log["events"].as_array().expect("events");
    assert_eq!(
        events[2]["change"],
        json!({"what": "comods", "added": "rhea"})
    );
    assert_eq!(
        events[4]["change"],
        json!({"what": "comods", "removed": "rhea"})
    );
    assert!(!log.to_string().contains("not in the spec"), "{log}");
}

#[tokio::test]
async fn without_records_the_comods_come_from_changes_and_from_my_arenas() {
    let s = site("comod-no-records", true).await;
    let (mut ws, zone_id) = s.linked_zone().await;
    // A zone before 0.3.1 sends events without records.
    for f in [
        event(1, "duel-pit", "requested", None),
        event(2, "duel-pit", "approved", None),
        changed(3, json!({"what": "comods", "added": "rhea"})),
        changed(4, json!({"what": "comods", "added": "orion"})),
        changed(5, json!({"what": "comods", "removed": "rhea"})),
        changed(6, json!({"what": "comods", "added": "orion"})),
    ] {
        send(&mut ws, f).await;
    }
    settle(&s, &mut ws, &zone_id).await;
    let (_, list) = s.public(&format!("/api/zones/{zone_id}/arenas")).await;
    assert_eq!(list["arenas"][0]["comods"], json!(["orion"]), "{list}");

    // list_my_arenas for a co-moderator: the arenas they help with, under `helping`, reach the
    // page as the zone gave them, and their records give the site the co-moderators.
    let mine = json!({"arenas": [],
        "helping": [with_comods(record("duel-pit", "active"), &["orion", "vega"])]});
    relay(&s, &mut ws, &zone_id, "list_my_arenas", mine.clone()).await;
    let (_, list) = s.public(&format!("/api/zones/{zone_id}/arenas")).await;
    assert_eq!(
        list["arenas"][0]["comods"],
        json!(["orion", "vega"]),
        "{list}"
    );

    // A record whose comods break the spec's rules is kept without them.
    let bad = json!({"arenas": [],
        "helping": [with_comods(record("duel-pit", "active"), &["orion", "Orion"])]});
    relay(&s, &mut ws, &zone_id, "list_my_arenas", bad).await;
    let (_, list) = s.public(&format!("/api/zones/{zone_id}/arenas")).await;
    assert_eq!(list["arenas"][0]["comods"], json!([]), "{list}");
    assert_eq!(list["arenas"][0]["owner"], "nova", "{list}");
}

#[tokio::test]
async fn owner_feature_ops_come_only_from_the_site_and_an_install_is_filled_in_from_the_catalogue()
{
    let s = site_with("owner-features", true, Some((catalogue(), 20))).await;
    let (mut ws, zone_id) = s.linked_zone().await;
    let ops = format!("/api/me/zones/{zone_id}/ops");
    let install = json!({"name": "duel-pit", "id": "example.round-mode", "version": "0.2.0",
        "settings": {"RoundSecs": "240"}});
    let set = json!({"name": "duel-pit", "id": "example.round-mode",
        "settings": {"RoundSecs": "300", "Layout": null}});
    let remove = json!({"name": "duel-pit", "id": "example.round-mode"});

    // All three change an arena, so all three need the site's Origin.
    for (op, args) in [
        ("install_arena_feature", &install),
        ("set_arena_feature_settings", &set),
        ("remove_arena_feature", &remove),
    ] {
        let (status, _, body) = s.post_raw(&ops, json!({"op": op, "args": args}), &[]).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{op}: {body}");
        assert!(body.contains("bad_origin"), "{body}");
    }
    // The page names the bundle; it cannot say where it comes from, and only listed ones go.
    let mut named = install.clone();
    named["url"] = json!("https://elsewhere.example/x.zip");
    let (status, answer) = s
        .call(
            Method::POST,
            &ops,
            Some(json!({"op": "install_arena_feature", "args": named})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    let mut unlisted = install.clone();
    unlisted["version"] = json!("9.9.9");
    let (status, answer) = s
        .call(
            Method::POST,
            &ops,
            Some(json!({"op": "install_arena_feature", "args": unlisted})),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{answer}");
    assert_eq!(answer["error"]["code"], "not_official");
    let quiet =
        tokio::time::timeout(std::time::Duration::from_millis(200), next_frame(&mut ws)).await;
    assert!(quiet.is_err(), "nothing was relayed");

    // An install reaches the zone with the bundle the catalogue lists.
    let mut sent = install.clone();
    sent["url"] = json!("https://example.org/features/files/example.round-mode-0.2.0.feature.zip");
    sent["sha256"] = json!(SHA);
    sent["signature"] = json!("feature-bundle-signature 1\nkey 00\nsig 00\n");
    let entry = json!({"id": "example.round-mode", "version": "0.2.0", "sha256": SHA,
        "name": "Round mode", "module": "round_mode", "pack": null,
        "settings": {"RoundSecs": "240"}, "state": "running", "error": null});
    let app = s.call(
        Method::POST,
        &ops,
        Some(json!({"op": "install_arena_feature", "args": install})),
    );
    let zone = answer_one(
        &mut ws,
        "install_arena_feature",
        sent.clone(),
        Ok(json!({"arena": "duel-pit", "feature": entry})),
    );
    let ((status, answer), ()) = tokio::join!(app, zone);
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["ok"]["feature"]["state"], "running");

    // Its stages can be followed as events, as an install of the zone's own.
    let app = s.post_raw(
        &ops,
        json!({"op": "install_arena_feature", "args": install}),
        &[("origin", ORIGIN), ("accept", "text/event-stream")],
    );
    let zone = async {
        let Frame::Req { id, op, .. } = next_frame(&mut ws).await else {
            panic!("req");
        };
        assert_eq!(op, "install_arena_feature");
        for stage in proto::STAGES {
            send(
                &mut ws,
                Frame::Progress {
                    id: id.clone(),
                    stage: stage.to_string(),
                },
            )
            .await;
        }
        send(
            &mut ws,
            Frame::Res {
                id,
                ok: ok(json!({"arena": "duel-pit", "feature": entry})),
                error: None,
            },
        )
        .await;
    };
    let ((status, ty, body), ()) = tokio::join!(app, zone);
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(ty.starts_with("text/event-stream"), "{ty}");
    let got = events(&body);
    let names: Vec<&str> = got.iter().map(|(e, _)| e.as_str()).collect();
    assert_eq!(
        names,
        ["progress", "progress", "progress", "progress", "done"]
    );
    assert_eq!(got[4].1["ok"]["arena"], "duel-pit");

    // Settings and removal go as the page sent them: no bundle to fill in.
    for (op, args, result) in [
        (
            "set_arena_feature_settings",
            &set,
            json!({"arena": "duel-pit", "changes": [{"key": "RoundSecs", "old": "240",
                "new": "300"}], "feature": entry}),
        ),
        (
            "remove_arena_feature",
            &remove,
            json!({"arena": "duel-pit", "removed": "example.round-mode"}),
        ),
    ] {
        let app = s.call(Method::POST, &ops, Some(json!({"op": op, "args": args})));
        let zone = answer_one(&mut ws, op, args.clone(), Ok(result.clone()));
        let ((status, answer), ()) = tokio::join!(app, zone);
        assert_eq!(status, StatusCode::OK, "{op}: {answer}");
        assert_eq!(answer["ok"], result);
    }
}

#[tokio::test]
async fn owner_feature_ops_refusals_reach_the_page_with_their_members() {
    let s = site_with("owner-feature-refusals", true, Some((catalogue(), 20))).await;
    let (mut ws, zone_id) = s.linked_zone().await;
    let ops = format!("/api/me/zones/{zone_id}/ops");
    let set = json!({"name": "duel-pit", "id": "example.round-mode",
        "settings": {"RoundSecs": "99999"}});
    let remove = json!({"name": "duel-pit", "id": "example.round-mode"});
    let install = json!({"name": "duel-pit", "id": "example.round-mode", "version": "0.2.0"});
    let mut sent_install = install.clone();
    sent_install["url"] =
        json!("https://example.org/features/files/example.round-mode-0.2.0.feature.zip");
    sent_install["sha256"] = json!(SHA);
    sent_install["signature"] = json!("feature-bundle-signature 1\nkey 00\nsig 00\n");

    // (op, the args the page sends, the args the zone gets, code, limit, status)
    type Case<'a> = (
        &'a str,
        &'a Value,
        &'a Value,
        &'a str,
        Option<&'a str>,
        StatusCode,
    );
    let cases: [Case; 13] = [
        (
            "install_arena_feature",
            &install,
            &sent_install,
            "not_for_owners",
            None,
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "install_arena_feature",
            &install,
            &sent_install,
            "wrong_version",
            None,
            StatusCode::CONFLICT,
        ),
        (
            "install_arena_feature",
            &install,
            &sent_install,
            "already_installed",
            None,
            StatusCode::CONFLICT,
        ),
        (
            "install_arena_feature",
            &install,
            &sent_install,
            "pack_conflict",
            None,
            StatusCode::CONFLICT,
        ),
        (
            "install_arena_feature",
            &install,
            &sent_install,
            "unmet",
            None,
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "install_arena_feature",
            &install,
            &sent_install,
            "limit_reached",
            Some("features"),
            StatusCode::CONFLICT,
        ),
        (
            "install_arena_feature",
            &install,
            &sent_install,
            "limit_reached",
            Some("arenas"),
            StatusCode::CONFLICT,
        ),
        (
            "set_arena_feature_settings",
            &set,
            &set,
            "bad_settings",
            None,
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "set_arena_feature_settings",
            &set,
            &set,
            "not_installed",
            None,
            StatusCode::CONFLICT,
        ),
        (
            "set_arena_feature_settings",
            &set,
            &set,
            "forbidden",
            None,
            StatusCode::FORBIDDEN,
        ),
        (
            "set_arena_feature_settings",
            &set,
            &set,
            "limit_reached",
            Some("per_minute"),
            StatusCode::CONFLICT,
        ),
        (
            "remove_arena_feature",
            &remove,
            &remove,
            "in_use",
            None,
            StatusCode::CONFLICT,
        ),
        (
            "remove_arena_feature",
            &remove,
            &remove,
            "wrong_state",
            None,
            StatusCode::CONFLICT,
        ),
    ];
    for (op, args, sent, code, limit, status) in cases {
        let mut error = json!({"code": code, "message": "No.", "stage": null,
            "rolled_back": false});
        if let Some(l) = limit {
            error["limit"] = json!(l);
        }
        if code == "bad_settings" {
            error["stage"] = json!("checking");
            error["settings"] = json!([{"key": "RoundSecs", "problem": "invalid"}]);
        }
        let app = s.call(Method::POST, &ops, Some(json!({"op": op, "args": args})));
        let zone = answer_one(&mut ws, op, sent.clone(), Err(error));
        let ((got, answer), ()) = tokio::join!(app, zone);
        assert_eq!(got, status, "{op} {code}: {answer}");
        assert_eq!(answer["error"]["code"], "zone_error");
        assert_eq!(answer["error"]["zone_code"], code, "{answer}");
        let detail = &answer["error"]["detail"];
        assert_eq!(
            detail.get("limit"),
            limit.map(|l| json!(l)).as_ref(),
            "{answer}"
        );
        assert_eq!(detail["rolled_back"], false, "{answer}");
        if code == "bad_settings" {
            assert_eq!(detail["stage"], "checking", "{answer}");
            assert_eq!(detail["settings"][0]["key"], "RoundSecs", "{answer}");
        }
    }
}

#[tokio::test]
async fn owner_feature_changes_are_logged_as_summaries() {
    let s = site("owner-feature-log", true).await;
    let (mut ws, zone_id) = s.linked_zone().await;
    for f in [
        event(1, "duel-pit", "requested", None),
        event(2, "duel-pit", "approved", None),
        changed(
            3,
            json!({"what": "feature_installed", "id": "example.round-mode",
                "version": "0.2.0", "url": "https://elsewhere.example/x.zip"}),
        ),
        changed(
            4,
            json!({"what": "feature_settings", "id": "example.round-mode",
                "settings": {"GreetMessage": "a private note"}}),
        ),
        changed(
            5,
            json!({"what": "feature_removed", "id": "example.round-mode"}),
        ),
    ] {
        send(&mut ws, f).await;
    }
    settle(&s, &mut ws, &zone_id).await;
    let (_, log) = s.public(&format!("/api/zones/{zone_id}/arena-log")).await;
    let events = log["events"].as_array().expect("events");
    assert_eq!(
        events[2]["change"],
        json!({"what": "feature_installed", "id": "example.round-mode", "version": "0.2.0"})
    );
    assert_eq!(
        events[3]["change"],
        json!({"what": "feature_settings", "id": "example.round-mode"})
    );
    assert_eq!(
        events[4]["change"],
        json!({"what": "feature_removed", "id": "example.round-mode"})
    );
    // The settings themselves, and anything the spec does not name, are not kept.
    let text = log.to_string();
    assert!(!text.contains("a private note"), "{log}");
    assert!(!text.contains("elsewhere.example"), "{log}");
}

#[tokio::test]
async fn rights_are_asked_of_the_zone_for_the_account_s_player_each_time() {
    let s = site("rights", true).await;
    let (mut ws, zone_id) = s.linked_zone().await;
    let path = format!("/api/me/zones/{zone_id}/rights");
    let mine = json!({
        "zone": {"group": "default", "level": "default", "capabilities": []},
        "arenas": [{"arena": "skyhall", "group": "arenaowner", "level": "smod", "from": "owner",
                    "record": "active", "capabilities": ["arena_settings", "seeprivfreq"]}]
    });
    for _ in 0..2 {
        // asked again each time: nothing is kept between calls
        let app = s.call(Method::GET, &path, None);
        let zone = answer_one(&mut ws, "my_rights", json!({}), Ok(mine.clone()));
        let ((status, body), ()) = tokio::join!(app, zone);
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["ok"]["zone"]["level"], "default", "{body}");
        assert_eq!(
            body["ok"]["arenas"][0]["capabilities"],
            json!(["arena_settings"]),
            "a capability the spec does not name is left out: {body}"
        );
    }

    // the zone's refusal reaches the page with its code
    let app = s.call(Method::GET, &path, None);
    let zone = answer_one(
        &mut ws,
        "my_rights",
        json!({}),
        Err(json!({"code": "scope_denied", "message": ""})),
    );
    let ((status, body), ()) = tokio::join!(app, zone);
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["error"]["code"], "zone_error", "{body}");
    assert_eq!(body["error"]["zone_code"], "scope_denied", "{body}");

    // an answer that is not a my_rights result
    let app = s.call(Method::GET, &path, None);
    let zone = answer_one(&mut ws, "my_rights", json!({}), Ok(json!({"arenas": []})));
    let ((status, body), ()) = tokio::join!(app, zone);
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");
    assert_eq!(body["error"]["code"], "zone_bad_answer", "{body}");

    // a binding that does not exist, and a query the route does not take
    let (status, body) = s
        .call(Method::GET, &format!("{path}?binding=b_other"), None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "no_binding", "{body}");

    // another account's real binding in this zone: refused, and the zone is not asked
    let (_, code) = s
        .call_as(
            &s.other,
            Method::POST,
            "/api/me/link-codes",
            Some(json!({"kind": "bind"})),
        )
        .await;
    send(
        &mut ws,
        Frame::Bind {
            reference: "b1".into(),
            code: proto::normalize_code(code["code"].as_str().expect("code")).expect("code"),
            name: "Vega".into(),
        },
    )
    .await;
    let Frame::Bound { binding, .. } = next_frame(&mut ws).await else {
        panic!("bound");
    };
    let (status, body) = s
        .call(Method::GET, &format!("{path}?binding={binding}"), None)
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "no_binding", "{body}");
    let quiet =
        tokio::time::timeout(std::time::Duration::from_millis(200), next_frame(&mut ws)).await;
    assert!(quiet.is_err(), "nothing was relayed");
    // and its owner may ask for theirs
    let theirs = format!("{path}?binding={binding}");
    let app = s.call_as(&s.other, Method::GET, &theirs, None);
    let zone = answer_one(&mut ws, "my_rights", json!({}), Ok(mine.clone()));
    let ((status, body), ()) = tokio::join!(app, zone);
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, _) = s.call(Method::GET, &format!("{path}?arena=x"), None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn an_owner_script_s_full_source_is_relayed_and_a_body_past_the_ops_limit_is_refused() {
    let s = site("script-source", true).await;
    let (mut ws, zone_id) = s.linked_zone().await;
    let ops = format!("/api/me/zones/{zone_id}/ops");
    // 64 KiB of Lua, with the quotes and line breaks JSON escapes: past the site's 16 KiB for
    // other requests (zone-link 0.27.0 allows a source of 65536 bytes).
    let line = "print(\"x\")\n";
    let source = line.repeat(65536 / line.len());
    assert!(source.len() > 60_000 && source.len() <= 65536);
    let args = json!({"name": "duel-pit", "script": "game", "source": source});
    let ok = json!({"arena": "duel-pit", "script": script_entry()});
    let app = s.call(
        Method::POST,
        &ops,
        Some(json!({"op": "set_arena_script", "args": args})),
    );
    let zone = answer_one(&mut ws, "set_arena_script", args.clone(), Ok(ok.clone()));
    // (a site that refused the source would leave the zone waiting: fail instead of hanging)
    let ((status, answer), ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(app, zone)
    })
    .await
    .expect("the source was relayed");
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["ok"], ok);
    // A body past the ops route's limit is refused before the zone hears of it.
    let huge = json!({"name": "duel-pit", "script": "game",
                      "source": "x".repeat(site_service::OPS_BODY_LIMIT)});
    let (status, _) = s
        .call(
            Method::POST,
            &ops,
            Some(json!({"op": "set_arena_script", "args": huge})),
        )
        .await;
    // (a body the site cannot read is its bad_request, as for any request)
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let quiet =
        tokio::time::timeout(std::time::Duration::from_millis(200), next_frame(&mut ws)).await;
    assert!(quiet.is_err(), "nothing was relayed");
    // Other routes keep the 16 KiB limit: a few spare bytes are read, 16 KiB of them are not.
    for (pad, past) in [(1024, false), (site_service::BODY_LIMIT, true)] {
        let (status, body) = s
            .call(
                Method::POST,
                "/api/me/link-codes",
                Some(json!({"kind": "x".repeat(pad)})),
            )
            .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let words = body["error"]["message"].as_str().unwrap_or_default();
        assert_eq!(words.contains("length limit"), past, "{pad}: {words}");
    }
}

/// Waits at most 5 seconds for a request and the zone's side of it: when the site refuses the
/// request, the zone never sees it, and the test fails here instead of hanging.
async fn relayed<T>(both: impl std::future::IntoFuture<Output = T>) -> T {
    tokio::time::timeout(std::time::Duration::from_secs(5), both)
        .await
        .expect("relayed to the zone and answered")
}

/// A request to the ops route whose body sends `first` and then nothing more, never ending.
fn stalled_op(zone_id: &str, session: &str, first: &str) -> Request<Body> {
    let chunk = axum::body::Bytes::from(first.to_owned());
    let stream = futures_util::stream::once(async move { Ok::<_, std::io::Error>(chunk) })
        .chain(futures_util::stream::pending());
    let mut req = Request::builder()
        .method(Method::POST)
        .uri(format!("/api/me/zones/{zone_id}/ops"))
        .header(header::ORIGIN, ORIGIN)
        .header(header::COOKIE, format!("{COOKIE}={session}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from_stream(stream))
        .expect("request");
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40000))));
    req
}

#[tokio::test(start_paused = true)]
async fn a_member_s_body_that_stalls_is_given_up_on_as_request_timeout() {
    let s = site("ops-body-stalls", true).await;
    let zone_id = "z-stalled";
    let req = stalled_op(zone_id, &s.session, "{\"op\": \"zone_info\", ");
    let started = tokio::time::Instant::now();
    let res = tokio::time::timeout(
        site_service::OPS_BODY_TIMEOUT * 2,
        s.app.clone().oneshot(req),
    )
    .await
    .expect("given up on, not hung")
    .expect("response");
    assert_eq!(res.status(), StatusCode::REQUEST_TIMEOUT);
    assert!(started.elapsed() >= site_service::OPS_BODY_TIMEOUT);
    let body = res.into_body().collect().await.expect("body").to_bytes();
    let answer: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(answer["error"]["code"], "request_timeout", "{answer}");
}

#[tokio::test]
async fn the_ops_route_checks_the_session_before_it_reads_the_body() {
    let s = site("ops-session-first", true).await;
    let (mut ws, zone_id) = s.linked_zone().await;
    // A stranger's body that never ends is refused at once, without waiting for it.
    let req = stalled_op(&zone_id, "not a session", "{\"op\": \"zone_info\", ");
    let res = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        s.app.clone().oneshot(req),
    )
    .await
    .expect("answered without reading the body")
    .expect("response");
    assert_eq!(res.status(), StatusCode::UNAUTHORIZED);
    // So is a stranger's body past the ops limit: they are told to sign in, not that it is long.
    let huge = json!({"op": "set_arena_script",
                      "args": {"source": "x".repeat(site_service::OPS_BODY_LIMIT)}});
    let (status, _) = s
        .call_as(
            "not a session",
            Method::POST,
            &format!("/api/me/zones/{zone_id}/ops"),
            Some(huge),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    // A body that is not sent as JSON is still the site's bad_request.
    let mut req = stalled_op(&zone_id, &s.session, "{}");
    req.headers_mut()
        .insert(header::CONTENT_TYPE, "text/plain".parse().expect("value"));
    let res = s.app.clone().oneshot(req).await.expect("response");
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let quiet =
        tokio::time::timeout(std::time::Duration::from_millis(200), next_frame(&mut ws)).await;
    assert!(quiet.is_err(), "nothing was relayed");
}

#[tokio::test]
async fn the_owner_look_op_s_refusals_reach_the_page() {
    let s = site("owner-look-refusals", true).await;
    let (mut ws, zone_id) = s.linked_zone().await;
    let ops = format!("/api/me/zones/{zone_id}/ops");
    let args = json!({"name": "duel-pit", "pack_id": "example.hud", "settings": {"accent": "x"}});
    for (code, status) in [
        ("no_such_pack", StatusCode::NOT_FOUND),
        ("bad_settings", StatusCode::UNPROCESSABLE_ENTITY),
        ("name_refused", StatusCode::CONFLICT),
    ] {
        let app = s.call(
            Method::POST,
            &ops,
            Some(json!({"op": "set_arena_zone_pack", "args": args})),
        );
        let zone = answer_one(
            &mut ws,
            "set_arena_zone_pack",
            args.clone(),
            Err(json!({"code": code, "message": "No."})),
        );
        let ((got, answer), ()) = tokio::join!(app, zone);
        assert_eq!(got, status, "{code}: {answer}");
        assert_eq!(answer["error"]["code"], "zone_error", "{code}");
        assert_eq!(answer["error"]["zone_code"], code);
    }
}

#[tokio::test]
async fn the_zone_pack_ops_are_relayed_and_a_configure_without_preview_is_a_change() {
    let s = site("zone-pack-ops", true).await;
    let (mut ws, zone_id) = s.linked_zone().await;
    let ops = format!("/api/me/zones/{zone_id}/ops");
    let packs = json!({"packs": [{"id": "example.look", "version": "1.0.0"}]});
    let app = s.call(Method::POST, &ops, Some(json!({"op": "list_zone_packs"})));
    let zone = answer_one(&mut ws, "list_zone_packs", json!({}), Ok(packs.clone()));
    let ((status, answer), ()) = tokio::join!(app, zone);
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer["ok"], packs);
    // The zone's refusal without the `features` scope reaches the page.
    let args = json!({"id": "example.look", "settings": {}});
    let app = s.call(
        Method::POST,
        &ops,
        Some(json!({"op": "configure_zone_pack", "args": args})),
    );
    let zone = answer_one(
        &mut ws,
        "configure_zone_pack",
        args.clone(),
        Err(json!({"code": "scope_denied", "message": "Staff only."})),
    );
    let ((status, answer), ()) = tokio::join!(app, zone);
    assert_eq!(status, StatusCode::FORBIDDEN, "{answer}");
    assert_eq!(answer["error"]["zone_code"], "scope_denied");
    // A configure without preview changes the zone, so it comes only from the site's own pages;
    // a preview changes nothing and may come from anywhere a read may.
    let (status, _, body) = s
        .post_raw(
            &ops,
            json!({"op": "configure_zone_pack", "args": args}),
            &[],
        )
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert!(body.contains("bad_origin"), "{body}");
    let mut preview = args.clone();
    preview["preview"] = json!(true);
    let app = s.post_raw(
        &ops,
        json!({"op": "configure_zone_pack", "args": preview}),
        &[],
    );
    let zone = answer_one(
        &mut ws,
        "configure_zone_pack",
        preview.clone(),
        Ok(json!({"changes": []})),
    );
    let ((status, _, body), ()) = tokio::join!(app, zone);
    assert_eq!(status, StatusCode::OK, "{body}");
}
