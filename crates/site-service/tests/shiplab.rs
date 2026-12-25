//! Ship Lab through the router with an in-process worker.
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode, header};
use serde_json::{Value, json};
use site_accounts::{Accounts, ManualClock, MemoryMailer};
use site_service::{
    AppState,
    ratelimit::RateLimiter,
    router,
    uploads::{SITE_MAX, Uploads},
};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tower::ServiceExt;

const ORIGIN: &str = "https://example.org";
const JOBS: &str = "/api/me/shiplab/jobs";
const STATUS: &str = "/api/shiplab/status";
/// The worker's limit on a `render` job as sent (its README, `POST /jobs`): a model of up to 20 MiB
/// as base64, and 64 KiB for its options.
const RENDER_JOB_MAX: usize = (20 * 1024 * 1024usize).div_ceil(3) * 4 + 64 * 1024;
/// A model of exactly 20 MiB, as base64.
const MODEL_20_MIB: usize = (20 * 1024 * 1024usize).div_ceil(3) * 4;

fn state() -> AppState {
    let clock = Arc::new(ManualClock::at(1_800_000_000));
    let accounts = Accounts::in_memory(ORIGIN, clock.clone(), Arc::new(MemoryMailer::new()))
        .expect("accounts");
    AppState::new(
        accounts,
        RateLimiter::new(clock.clone()),
        clock,
        ORIGIN,
        false,
        true,
    )
}

async fn call(app: &Router, path: &str, token: &str, body: Option<Value>, expected: u16) -> Value {
    let mut req = Request::builder()
        .uri(path)
        .header(header::ORIGIN, ORIGIN)
        .header(header::CONTENT_TYPE, "application/json");
    if !token.is_empty() {
        req = req.header(header::COOKIE, format!("__Host-fsid={token}"));
    }
    if body.is_some() {
        req = req.method("POST");
    }
    let res = app
        .clone()
        .oneshot(
            req.body(Body::from(body.map(|v| v.to_string()).unwrap_or_default()))
                .expect("request"),
        )
        .await
        .expect("response");
    let status = res.status();
    let bytes = to_bytes(res.into_body(), usize::MAX).await.expect("body");
    assert_eq!(status, expected, "{path}: {bytes:?}");
    serde_json::from_slice(&bytes).expect("json")
}

#[tokio::test]
async fn no_worker() {
    let app = router(state());
    call(&app, STATUS, "", None, 404).await;
    call(&app, JOBS, "", Some(json!({})), 404).await;
    call(&app, &format!("{JOBS}/one"), "", None, 404).await;
    call(&app, &format!("{JOBS}/one/keep"), "", Some(json!({})), 404).await;
}

#[tokio::test]
async fn free_jobs_and_private_results() {
    let st = state();
    let signup = |name| {
        st.accounts()
            .sign_up_without_email(name, "correct horse")
            .expect("signup")
            .token
    };
    let nova = signup("Nova");
    let vega = signup("Vega");
    let owner = st
        .accounts()
        .account_for_session(&nova)
        .expect("account")
        .id;
    let dir = std::env::temp_dir().join(format!("site-shiplab-{}", std::process::id()));
    let uploads =
        Uploads::new(dir.clone(), "https://files.example.org/u/", SITE_MAX).expect("uploads");
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let worker = move |path: String, body: Option<Value>| {
        count.fetch_add(1, Ordering::Relaxed);
        async move {
            let value = match path.as_str() {
                "/jobs/down" => return (StatusCode::SERVICE_UNAVAILABLE, vec![]),
                "/jobs/pending" => json!({"account_id":owner,"kind":"render"}),
                "/health" => json!({
                    "ok": true,
                    "kinds": ["render", "front", "turn", "graphic"],
                    "providers": {"pixellab": false, "tripo": true, "blender": true},
                }),
                p if p.starts_with("/jobs?kind=") => {
                    let job = body.expect("job");
                    assert_eq!(job["account_id"], owner);
                    assert!(matches!(
                        job["kind"].as_str(),
                        Some("render" | "front" | "turn" | "graphic")
                    ));
                    assert_eq!(Some(&p["/jobs?kind=".len()..]), job["kind"].as_str());
                    json!({"id":"one"})
                }
                "/jobs/one" => {
                    json!({"kind":"render","account_id":owner,"credit":{"source":"model","provider":"shiplab"}})
                }
                "/jobs/one/file" => return (StatusCode::OK, png(360, 144)),
                "/jobs/two" => {
                    json!({"kind":"graphic","sheet":"bombs","account_id":owner,"credit":{"source":"procedural"}})
                }
                "/jobs/two/file" => return (StatusCode::OK, png(160, 208)),
                _ => panic!("{path}"),
            };
            (StatusCode::OK, value.to_string().into_bytes())
        }
    };
    let app = router(
        st.with_uploads(Arc::new(uploads))
            .with_shiplab_worker(worker),
    );
    let req = Request::post(JOBS)
        .header(header::COOKIE, format!("__Host-fsid={nova}"))
        .body(Body::empty())
        .expect("request");
    assert_eq!(
        app.clone().oneshot(req).await.expect("response").status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        call(&app, STATUS, "", None, 200).await,
        json!({"render":true,"prompt":false,"tripo":false})
    );
    let render = Some(json!({"kind":"render","account_id":-1}));
    call(&app, JOBS, "", render.clone(), 401).await;
    call(&app, JOBS, &nova, Some(json!({"kind":"prompt"})), 404).await;
    call(
        &app,
        JOBS,
        &nova,
        Some(json!({"kind":"graphic","mode":"restyle"})),
        404,
    )
    .await;
    // The worker's limits, on the job as it is sent: a render job's model may be 20 MiB as
    // base64, any other job at most 3 MiB. Refused jobs use up none of the hour's jobs.
    let render_of = |n: usize| json!({"kind":"render","model":"A".repeat(n)});
    let front_of = |n: usize| json!({"kind":"front","picture":"A".repeat(n)});
    let frame = render_of(0).to_string().len();
    call(&app, JOBS, &nova, Some(render_of(RENDER_JOB_MAX)), 413).await;
    // Within the limit as the player sent it, over it once the site adds the account id.
    let at_limit = call(
        &app,
        JOBS,
        &nova,
        Some(render_of(RENDER_JOB_MAX - frame)),
        413,
    )
    .await;
    assert_eq!(at_limit["error"]["code"], "too_large");
    call(&app, JOBS, &nova, Some(front_of(3 * 1024 * 1024)), 413).await;
    // Exactly at each kind's limit as sent, the account id the site adds included, is accepted
    // (the worker refuses only a job over it); one byte more is refused.
    let id_member = r#","account_id":"#.len() + owner.to_string().len();
    let front_frame = front_of(0).to_string().len() + id_member;
    let over = call(
        &app,
        JOBS,
        &nova,
        Some(front_of(3 * 1024 * 1024 - front_frame + 1)),
        413,
    )
    .await;
    assert_eq!(over["error"]["message"], "A job is at most 3 MiB.");
    call(
        &app,
        JOBS,
        &nova,
        Some(front_of(3 * 1024 * 1024 - front_frame)),
        200,
    )
    .await;
    let render_frame = frame + id_member;
    let over = call(
        &app,
        JOBS,
        &nova,
        Some(render_of(RENDER_JOB_MAX - render_frame + 1)),
        413,
    )
    .await;
    assert_eq!(
        over["error"]["message"],
        "A render job is at most 26.7 MiB as sent: a model of up to 20 MiB, as base64, and its options."
    );
    call(
        &app,
        JOBS,
        &nova,
        Some(render_of(RENDER_JOB_MAX - render_frame)),
        200,
    )
    .await;
    assert_eq!(
        call(&app, JOBS, &nova, Some(render_of(MODEL_20_MIB)), 200).await["id"],
        "one"
    );
    // two of the hour's six render jobs are used
    for _ in 0..4 {
        assert_eq!(
            call(&app, JOBS, &nova, render.clone(), 200).await["id"],
            "one"
        );
    }
    call(&app, JOBS, &nova, render, 429).await;
    for i in 0..119 {
        let job = match i % 3 {
            0 => json!({"kind":"front"}),
            1 => json!({"kind":"turn"}),
            _ => json!({"kind":"graphic","mode":"random"}),
        };
        call(&app, JOBS, &nova, Some(job), 200).await;
    }
    call(&app, JOBS, &nova, Some(json!({"kind":"turn"})), 429).await;
    let job = format!("{JOBS}/one");
    let keep = format!("{job}/keep");
    let details = Some(json!({"name":"Scout","made_by":"Nova","sheet":"ship3"}));
    call(&app, &job, &vega, None, 404).await;
    call(&app, &keep, &vega, details.clone(), 404).await;
    call(&app, &job, &nova, None, 200).await;
    let before = calls.load(Ordering::Relaxed);
    let req = Request::post(&keep)
        .header(header::COOKIE, format!("__Host-fsid={nova}"))
        .body(Body::empty())
        .expect("request");
    assert_eq!(
        app.clone().oneshot(req).await.expect("response").status(),
        403
    );
    assert_eq!(calls.load(Ordering::Relaxed), before);
    call(
        &app,
        &format!("{JOBS}/down/keep"),
        &nova,
        details.clone(),
        502,
    )
    .await;
    for _ in 0..2 {
        let pending = call(
            &app,
            &format!("{JOBS}/pending/keep"),
            &nova,
            details.clone(),
            409,
        )
        .await;
        assert_eq!(pending["error"]["code"], "not_ready");
    }
    let item = call(&app, &keep, &nova, details.clone(), 201).await;
    let before = calls.load(Ordering::Relaxed);
    assert_eq!(
        call(&app, &keep, &nova, details.clone(), 409).await,
        json!({"error":"already_kept"})
    );
    assert_eq!(calls.load(Ordering::Relaxed), before);
    call(&app, &keep, &vega, details, 404).await;
    let armory = call(&app, "/api/me/armory", &nova, None, 200).await;
    assert_eq!(armory["items"].as_array().expect("items").len(), 1);
    assert_eq!(item["sheet"], "ship3");
    assert_eq!(item["credit"]["source"], "model");
    assert_eq!(item["credit"]["provider"], "shiplab");
    let graphic = call(
        &app,
        &format!("{JOBS}/two/keep"),
        &nova,
        Some(json!({"name":"Blast","made_by":"Nova"})),
        201,
    )
    .await;
    assert_eq!(graphic["sheet"], "bombs");
    assert_eq!(graphic["credit"]["source"], "procedural");
    std::fs::remove_dir_all(dir).expect("cleanup");
}

#[tokio::test]
async fn worker_replies_that_do_not_decode_and_jobs_it_refuses() {
    let st = state();
    let nova = st
        .accounts()
        .sign_up_without_email("Nova", "correct horse")
        .expect("signup")
        .token;
    let owner = st
        .accounts()
        .account_for_session(&nova)
        .expect("account")
        .id;
    let health = Arc::new(AtomicUsize::new(0));
    let jobs = Arc::new(AtomicUsize::new(0));
    let h = health.clone();
    let j = jobs.clone();
    let worker = move |path: String, body: Option<Value>| {
        let h = h.clone();
        let j = j.clone();
        async move {
            match path.as_str() {
                "/health" => match h.fetch_add(1, Ordering::Relaxed) {
                    0 => (StatusCode::OK, b"not json".to_vec()),
                    _ => (
                        StatusCode::OK,
                        json!({"ok":true,"kinds":["render"],"providers":{"pixellab":false,"tripo":false,"blender":"yes"}})
                            .to_string()
                            .into_bytes(),
                    ),
                },
                "/jobs?kind=render" => {
                    let job = body.expect("job");
                    assert_eq!(job["account_id"], owner);
                    match j.fetch_add(1, Ordering::Relaxed) {
                        0 => (StatusCode::OK, b"not json".to_vec()),
                        _ => (StatusCode::UNPROCESSABLE_ENTITY, vec![]),
                    }
                }
                "/jobs/one" => (StatusCode::OK, b"not json".to_vec()),
                _ => panic!("{path}"),
            }
        }
    };
    let app = router(st.with_shiplab_worker(worker));
    // A health reply that does not decode, then one whose blender is not a boolean.
    for _ in 0..2 {
        assert_eq!(
            call(&app, STATUS, "", None, 502).await["error"]["code"],
            "worker_error"
        );
    }
    let render = Some(json!({"kind":"render","data":"x"}));
    // A job reply that does not decode, then a job the worker refuses with its own 4xx.
    assert_eq!(
        call(&app, JOBS, &nova, render.clone(), 502).await["error"]["code"],
        "worker_error"
    );
    assert_eq!(
        call(&app, JOBS, &nova, render, 422).await["error"]["code"],
        "job_refused"
    );
    // A job read whose reply does not decode.
    assert_eq!(
        call(&app, &format!("{JOBS}/one"), &nova, None, 502).await["error"]["code"],
        "worker_error"
    );
}

/// The site's status from the worker's `/health`, as the worker's README gives it.
#[tokio::test]
async fn status_reads_the_workers_health() {
    let replies = [
        // Everything set up.
        (
            json!({"ok":true,"kinds":["render","ship","tripo"],"providers":{"pixellab":true,"tripo":true,"blender":true}}),
            Some(json!({"render":true,"prompt":true,"tripo":true})),
        ),
        // No Blender: no renders, and no Tripo models, which Blender renders.
        (
            json!({"ok":true,"kinds":["render","ship","tripo"],"providers":{"pixellab":true,"tripo":true,"blender":false}}),
            Some(json!({"render":false,"prompt":true,"tripo":false})),
        ),
        // Providers set up for kinds this worker doesn't make.
        (
            json!({"ok":true,"kinds":["front","graphic"],"providers":{"pixellab":true,"tripo":true,"blender":true}}),
            Some(json!({"render":false,"prompt":false,"tripo":false})),
        ),
        // Kinds it makes, with their providers not set up.
        (
            json!({"ok":true,"kinds":["render","ship","tripo"],"providers":{"pixellab":false,"tripo":false,"blender":true}}),
            Some(json!({"render":true,"prompt":false,"tripo":false})),
        ),
        // Shapes the worker doesn't answer: the site's old flags, a missing provider, no kinds, not ok.
        (json!({"render":true,"prompt":false,"tripo":false}), None),
        (
            json!({"ok":true,"kinds":["render"],"providers":{"pixellab":false,"blender":true}}),
            None,
        ),
        (
            json!({"ok":true,"providers":{"pixellab":false,"tripo":false,"blender":true}}),
            None,
        ),
        (
            json!({"ok":false,"kinds":["render"],"providers":{"pixellab":false,"tripo":false,"blender":true}}),
            None,
        ),
    ];
    let next = Arc::new(AtomicUsize::new(0));
    let health: Vec<Value> = replies.iter().map(|(h, _)| h.clone()).collect();
    let n = next.clone();
    let worker = move |path: String, _body: Option<Value>| {
        assert_eq!(path, "/health");
        let reply = health[n.fetch_add(1, Ordering::Relaxed)].to_string();
        async move { (StatusCode::OK, reply.into_bytes()) }
    };
    let app = router(state().with_shiplab_worker(worker));
    for (health, expected) in replies {
        match expected {
            Some(flags) => assert_eq!(call(&app, STATUS, "", None, 200).await, flags, "{health}"),
            None => assert_eq!(
                call(&app, STATUS, "", None, 502).await["error"]["code"],
                "worker_error",
                "{health}"
            ),
        }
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
