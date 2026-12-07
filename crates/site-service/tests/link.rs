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
use site_service::ratelimit::RateLimiter;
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
}

impl Drop for Site {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn site(tag: &str, with_link: bool) -> Site {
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
    let mut state = AppState::new(
        accounts,
        RateLimiter::new(clock.clone()),
        clock.clone(),
        ORIGIN,
        false,
        true,
    );
    if with_link {
        let link = Link::open(&path, LinkKey::from_bytes([3; 32]), clock).expect("link");
        state = state.with_link(Arc::new(link));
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
    }
}

impl Site {
    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut b = Request::builder()
            .method(method)
            .uri(path)
            .header(header::ORIGIN, ORIGIN)
            .header(header::COOKIE, format!("{COOKIE}={}", self.session));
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
