//! Owner uploads: what is taken, what is refused, the limits, how files are served (only ever as
//! downloads) and how old ones go.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::Value;
use sha2::{Digest, Sha256};
use site_accounts::{Accounts, ManualClock, MemoryMailer};
use site_link::proto::{self, Claim, Frame, Software};
use site_link::{CodeKind, Link, LinkKey, ZoneSession};
use site_service::ratelimit::{Limit, RateLimiter, Scope};
use site_service::uploads::{self, Uploads};
use site_service::{AppState, router};
use tower::ServiceExt;

const ORIGIN: &str = "https://example.org";
const COOKIE: &str = "__Host-fsid";
const BASE: &str = "https://files.example.org/u";
const UPLOAD_HOST: &str = "files.example.org";

struct Site {
    dir: PathBuf,
    app: Router,
    state: AppState,
    clock: Arc<ManualClock>,
    session: String,
    other: String,
    /// An account that owns no arena.
    stranger: String,
    /// The zones' connections, kept open.
    _zones: Vec<ZoneSession>,
}

impl Drop for Site {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn site(tag: &str, with_uploads: bool, rate: Option<u32>) -> Site {
    site_with(tag, with_uploads, rate, uploads::SITE_MAX)
}

/// Links a zone for the account by a claim typed by `name`, and has the zone say that `name`
/// asked for an arena (`state` "requested") or had one and `kind` happened to it.
fn own_arena(link: &Arc<Link>, account: i64, name: &str, kind: &str) -> ZoneSession {
    let (mut z, _rx) = link.session().expect("room");
    let code = link.new_code(account, CodeKind::Claim).expect("code");
    let hello = Frame::Hello {
        protocol: 1,
        software: Software {
            name: "test-zone".into(),
            version: "1.0.0".into(),
        },
        ops: vec!["zone_info".into()],
        scopes: vec!["read".into()],
        zone_id: None,
        claim: Some(Claim {
            code: proto::normalize_code(&code.code).expect("code"),
            name: Some(name.into()),
        }),
    };
    assert!(z.on_text(&hello.to_text()));
    let owner = name.to_lowercase();
    for (seq, kind) in [(1, "requested"), (2, kind)] {
        let serde_json::Value::Object(event) = serde_json::json!({"seq": seq,
            "at": 1_800_000_000 + seq, "arena": "duel-pit", "kind": kind, "owner": owner,
            "by": owner, "reason": if kind == "declined" { Some("No.") } else { None }})
        else {
            unreachable!()
        };
        let f = Frame::ArenaEvent {
            event,
            record: None,
        };
        assert!(z.on_text(&f.to_text()), "{kind}");
    }
    z
}

fn site_with(tag: &str, with_uploads: bool, rate: Option<u32>, max: i64) -> Site {
    let dir = std::env::temp_dir().join(format!("site-service-up-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    let clock = Arc::new(ManualClock::at(1_800_000_000));
    let path = dir.join("site.db");
    let accounts =
        Accounts::open(&path, ORIGIN, clock.clone(), Arc::new(MemoryMailer::new())).expect("open");
    let nova = accounts
        .sign_up_without_email("Nova", "correct horse")
        .expect("sign up");
    let vega = accounts
        .sign_up_without_email("Vega", "battery staple")
        .expect("sign up");
    let orion = accounts
        .sign_up_without_email("Orion", "horse battery")
        .expect("sign up");
    let link =
        Arc::new(Link::open(&path, LinkKey::from_bytes([3; 32]), clock.clone()).expect("link"));
    let zones = vec![
        own_arena(&link, nova.account.id, "Nova", "approved"),
        own_arena(&link, vega.account.id, "Vega", "requested"),
        // Orion's request was declined: no arena, no uploads.
        own_arena(&link, orion.account.id, "Orion", "declined"),
    ];
    let (session, other, stranger) = (nova.token, vega.token, orion.token);
    let mut limits = RateLimiter::new(clock.clone());
    if let Some(n) = rate {
        limits = limits.with_limit(
            Scope::Uploads,
            Limit {
                burst: n,
                per_secs: 600,
            },
        );
    }
    let mut state =
        AppState::new(accounts, limits, clock.clone(), ORIGIN, false, true).with_link(link);
    if with_uploads {
        let up = Uploads::new(dir.join("uploads"), &format!("{BASE}/"), max).expect("uploads");
        state = state.with_uploads(Arc::new(up));
    }
    Site {
        dir,
        app: router(state.clone()),
        state,
        clock,
        session,
        other,
        stranger,
        _zones: zones,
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
}

impl Site {
    async fn send(
        &self,
        method: Method,
        path: &str,
        session: Option<&str>,
        origin: bool,
        body: Vec<u8>,
        length: bool,
    ) -> Answer {
        let mut b = Request::builder().method(method).uri(path);
        if let Some(s) = session {
            b = b.header(header::COOKIE, format!("{COOKIE}={s}"));
        }
        if origin {
            b = b.header(header::ORIGIN, ORIGIN);
        }
        if path.starts_with("/u/") {
            b = b.header(header::HOST, UPLOAD_HOST);
        }
        if length {
            b = b.header(header::CONTENT_LENGTH, body.len());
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

    async fn upload(&self, kind: &str, body: Vec<u8>) -> Answer {
        self.send(
            Method::POST,
            &format!("/api/me/uploads?kind={kind}"),
            Some(&self.session),
            true,
            body,
            true,
        )
        .await
    }

    async fn get(&self, path: &str) -> Answer {
        self.send(Method::GET, path, None, false, Vec::new(), false)
            .await
    }

    async fn mine(&self) -> Value {
        let a = self
            .send(
                Method::GET,
                "/api/me/uploads",
                Some(&self.session),
                false,
                Vec::new(),
                false,
            )
            .await;
        assert_eq!(a.status, StatusCode::OK);
        a.json()
    }

    fn files(&self) -> Vec<String> {
        // Files only: Armory files have their own sub-folder.
        let mut v: Vec<String> = std::fs::read_dir(self.dir.join("uploads"))
            .expect("dir")
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }
}

fn map(tiles: usize) -> Vec<u8> {
    (0..tiles)
        .flat_map(|i| ((i as u32 % 1024) | (1 << 24)).to_le_bytes())
        .collect()
}

/// A level file of one section whose packed bytes make it `size` long (headers checked only).
fn lvz(size: usize) -> Vec<u8> {
    let mut b = b"CONT".to_vec();
    b.extend(1u32.to_le_bytes());
    b.extend(b"CONT");
    b.extend(10u32.to_le_bytes());
    b.extend(0u32.to_le_bytes());
    let packed = size - (b.len() + 4 + 2);
    b.extend((packed as u32).to_le_bytes());
    b.extend(b"a");
    b.push(0);
    b.resize(size, 0x78);
    b
}

fn zip() -> Vec<u8> {
    let mut z = b"PK\x03\x04".to_vec();
    z.extend([0u8; 40]);
    z.extend(b"PK\x05\x06");
    z.extend([0u8; 18]);
    z
}

#[tokio::test]
async fn an_upload_is_kept_under_a_random_name_and_served_only_as_a_download() {
    let s = site("kept", true, None);
    let body = map(16);
    let a = s.upload("map", body.clone()).await;
    assert_eq!(a.status, StatusCode::CREATED, "{}", a.json());
    let up = a.json();
    let name = up["name"].as_str().expect("name").to_owned();
    assert!(
        uploads::is_upload_name(&name) && name.ends_with(".lvl"),
        "{name}"
    );
    assert_eq!(up["url"], format!("{BASE}/{name}"));
    assert_eq!(up["size"], body.len());
    assert_eq!(up["sha256"], site_link::proto::hex(&Sha256::digest(&body)));
    assert_eq!(up["kind"], "map");
    // The URL says nothing about who uploaded it: one segment, the random name, with no pilot
    // name in it and no account id before it. (A bare "1" is no test: a random hex name starts
    // with it one time in 16.)
    let path = up["url"].as_str().expect("url")[BASE.len()..].trim_start_matches('/');
    assert_eq!(path, name, "{up}");
    assert!(!path.to_ascii_lowercase().contains("nova"), "{up}");
    for prefix in ["1/", "1-", "1_", "1."] {
        assert!(!path.starts_with(prefix), "{up}");
    }
    assert_eq!(s.files(), vec![name.clone()], "nothing left aside");

    let got = s.get(&format!("/u/{name}")).await;
    assert_eq!(got.status, StatusCode::OK);
    // Only on the upload host: never the site's own, another, or none.
    for host in [
        Some("EXAMPLE.org"),
        Some("other.example.org"),
        Some("files.example.org.example"),
        None,
    ] {
        let mut b = Request::builder().uri(format!("/u/{name}"));
        if let Some(h) = host {
            b = b.header(header::HOST, h);
        }
        let mut req = b.body(Body::empty()).expect("request");
        req.extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([192, 0, 2, 9], 40000))));
        let res = s.app.clone().oneshot(req).await.expect("response");
        assert_eq!(res.status(), StatusCode::NOT_FOUND, "{host:?}");
    }
    let mut req = Request::builder()
        .uri(format!("/u/{name}"))
        .header(header::HOST, "FILES.example.org")
        .body(Body::empty())
        .expect("request");
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([192, 0, 2, 9], 40000))));
    let res = s.app.clone().oneshot(req).await.expect("response");
    assert_eq!(res.status(), StatusCode::OK, "the host in any case");
    assert_eq!(got.bytes, body);
    let h = |k: &str| {
        got.headers
            .get(k)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    assert_eq!(
        h("content-type").as_deref(),
        Some("application/octet-stream")
    );
    assert_eq!(
        h("content-disposition"),
        Some(format!("attachment; filename=\"{name}\""))
    );
    assert_eq!(h("x-content-type-options").as_deref(), Some("nosniff"));
    assert_eq!(
        h("content-security-policy").as_deref(),
        Some("default-src 'none'; sandbox")
    );

    let mine = s.mine().await;
    assert_eq!(mine["uploads"][0]["name"], name.as_str());
    assert_eq!(mine["limits"]["map"], uploads::MAP_MAX);

    // The other kinds.
    let a = s.upload("file", lvz(4096)).await;
    assert_eq!(a.status, StatusCode::CREATED, "{}", a.json());
    assert!(a.json()["name"].as_str().expect("name").ends_with(".lvz"));
    let a = s.upload("pack", zip()).await;
    assert_eq!(a.status, StatusCode::CREATED, "{}", a.json());
    assert!(a.json()["name"].as_str().expect("name").ends_with(".zip"));
}

#[tokio::test]
async fn nothing_that_is_not_its_kind_is_kept() {
    let s = site("kind", true, Some(100));
    let page = b"<!doctype html><script>document.cookie</script>".to_vec();
    for kind in ["map", "file", "pack"] {
        let a = s.upload(kind, page.clone()).await;
        assert_eq!(a.status, StatusCode::UNPROCESSABLE_ENTITY, "{kind}");
        assert_eq!(a.json()["error"]["code"], "invalid_file");
    }
    // A pack is not a map, a map is not a level file.
    let a = s.upload("map", zip()).await;
    assert_eq!(a.status, StatusCode::UNPROCESSABLE_ENTITY);
    let a = s.upload("file", map(4)).await;
    assert_eq!(a.status, StatusCode::UNPROCESSABLE_ENTITY);
    let a = s.upload("map", Vec::new()).await;
    assert_eq!(a.status, StatusCode::BAD_REQUEST);
    for q in ["", "?kind=html", "?kind=map&owner=nova"] {
        let a = s
            .send(
                Method::POST,
                &format!("/api/me/uploads{q}"),
                Some(&s.session),
                true,
                map(1),
                true,
            )
            .await;
        assert_eq!(a.status, StatusCode::BAD_REQUEST, "{q}");
    }
    assert!(s.files().is_empty(), "{:?}", s.files());
    assert_eq!(s.mine().await["uploads"], Value::Array(vec![]));
}

#[tokio::test]
async fn each_kind_has_its_size_whether_or_not_the_length_is_said() {
    let s = site("size", true, Some(100));
    let over = map(uploads::MAP_MAX / 4 + 1);
    for length in [true, false] {
        let a = s
            .send(
                Method::POST,
                "/api/me/uploads?kind=map",
                Some(&s.session),
                true,
                over.clone(),
                length,
            )
            .await;
        assert_eq!(
            a.status,
            StatusCode::PAYLOAD_TOO_LARGE,
            "length said: {length}"
        );
        assert_eq!(a.json()["error"]["code"], "too_large");
    }
    let a = s.upload("map", map(uploads::MAP_MAX / 4)).await;
    assert_eq!(a.status, StatusCode::CREATED, "the most a map may be");
    let a = s.upload("file", lvz(uploads::FILE_MAX + 1)).await;
    assert_eq!(a.status, StatusCode::PAYLOAD_TOO_LARGE);
    let a = s.upload("file", lvz(uploads::FILE_MAX)).await;
    assert_eq!(a.status, StatusCode::CREATED);
    assert_eq!(s.files().len(), 2);
}

#[tokio::test]
async fn only_a_signed_in_account_uploads_and_only_from_the_site() {
    let s = site("who", true, None);
    let path = "/api/me/uploads?kind=map";
    let a = s.send(Method::POST, path, None, true, map(1), true).await;
    assert_eq!(a.status, StatusCode::UNAUTHORIZED);
    let a = s
        .send(Method::POST, path, Some(&s.session), false, map(1), true)
        .await;
    assert_eq!(a.status, StatusCode::FORBIDDEN);
    assert_eq!(a.json()["error"]["code"], "bad_origin");
    let mut req = Request::builder()
        .method(Method::POST)
        .uri(path)
        .header(header::COOKIE, format!("{COOKIE}={}", s.session))
        .header(header::ORIGIN, "https://elsewhere.example")
        .body(Body::from(map(1)))
        .expect("request");
    req.extensions_mut()
        .insert(ConnectInfo(SocketAddr::from(([192, 0, 2, 9], 40000))));
    let res = s.app.clone().oneshot(req).await.expect("response");
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
    assert!(s.files().is_empty());

    // A site without uploads has none of it.
    let off = site("off", false, None);
    let a = off.upload("map", map(1)).await;
    assert_eq!(a.status, StatusCode::NOT_FOUND);
    let a = off.get("/u/0123456789abcdef0123456789abcdef.lvl").await;
    assert_eq!(a.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn an_account_has_uploads_a_day_room_in_all_and_a_rate() {
    let s = site("limits", true, Some(1000));
    for _ in 0..uploads::PER_DAY {
        assert_eq!(s.upload("map", map(1)).await.status, StatusCode::CREATED);
    }
    let a = s.upload("map", map(1)).await;
    assert_eq!(a.status, StatusCode::TOO_MANY_REQUESTS, "{}", a.json());
    assert_eq!(a.json()["error"]["code"], "limit_reached");
    assert_eq!(a.json()["error"]["detail"]["limit"], "per_day");
    s.clock.advance(86_400);
    assert_eq!(s.upload("map", map(1)).await.status, StatusCode::CREATED);

    // Room: the bytes all of an account's uploads hold.
    let big = uploads::FILE_MAX;
    let fits = ((uploads::STORAGE as usize) - (uploads::PER_DAY as usize + 1) * 4) / big;
    s.clock.advance(86_400);
    for _ in 0..fits {
        let a = s.upload("file", lvz(big)).await;
        assert_eq!(a.status, StatusCode::CREATED, "{}", a.json());
    }
    let a = s.upload("file", lvz(big)).await;
    assert_eq!(a.status, StatusCode::CONFLICT, "{}", a.json());
    assert_eq!(a.json()["error"]["detail"]["limit"], "storage");
    // Another account has its own.
    let a = s
        .send(
            Method::POST,
            "/api/me/uploads?kind=file",
            Some(&s.other),
            true,
            lvz(big),
            true,
        )
        .await;
    assert_eq!(a.status, StatusCode::CREATED);
    // Removing one makes room.
    let name = s.mine().await["uploads"][0]["name"]
        .as_str()
        .expect("name")
        .to_owned();
    let a = s
        .send(
            Method::DELETE,
            &format!("/api/me/uploads/{name}"),
            Some(&s.session),
            true,
            Vec::new(),
            false,
        )
        .await;
    assert_eq!(a.status, StatusCode::NO_CONTENT);
    assert_eq!(
        s.get(&format!("/u/{name}")).await.status,
        StatusCode::NOT_FOUND
    );
    assert_eq!(s.upload("file", lvz(big)).await.status, StatusCode::CREATED);

    // The rate, apart from the daily count.
    let r = site("rate", true, None);
    let burst = Scope::Uploads.default_limit().burst;
    for _ in 0..burst {
        assert_eq!(r.upload("map", map(1)).await.status, StatusCode::CREATED);
    }
    let a = r.upload("map", map(1)).await;
    assert_eq!(a.status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(a.json()["error"]["code"], "rate_limited");
}

#[tokio::test]
async fn an_account_removes_only_its_own_uploads_and_only_known_names_are_served() {
    let s = site("own", true, None);
    let name = s.upload("map", map(2)).await.json()["name"]
        .as_str()
        .expect("name")
        .to_owned();
    let a = s
        .send(
            Method::DELETE,
            &format!("/api/me/uploads/{name}"),
            Some(&s.other),
            true,
            Vec::new(),
            false,
        )
        .await;
    assert_eq!(a.status, StatusCode::NOT_FOUND);
    assert_eq!(s.get(&format!("/u/{name}")).await.status, StatusCode::OK);
    // A file in the folder that no account holds, and names that are not uploads.
    let stray = "fedcba9876543210fedcba9876543210.lvl";
    std::fs::write(s.dir.join("uploads").join(stray), b"x").expect("write");
    std::fs::write(s.dir.join("site.db"), b"secret").expect("write");
    for path in [
        format!("/u/{stray}"),
        format!("/u/{}", name.to_uppercase()),
        format!("/u/{name}.html"),
        "/u/..%2Fsite.db".to_owned(),
        "/u/.part-0123456789abcdef0123456789abcdef.lvl".to_owned(),
    ] {
        assert_eq!(s.get(&path).await.status, StatusCode::NOT_FOUND, "{path}");
    }
}

#[tokio::test]
async fn old_uploads_and_files_no_account_holds_are_removed() {
    let s = site("prune", true, None);
    let name = s.upload("map", map(2)).await.json()["name"]
        .as_str()
        .expect("name")
        .to_owned();
    let folder = s.dir.join("uploads");
    let stray = "fedcba9876543210fedcba9876543210.lvz";
    let part = ".part-00000000000000000000000000000000.lvl";
    let fresh = "11111111111111111111111111111111.zip";
    let keep = "notes.txt";
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
    for f in [stray, part, fresh, keep] {
        std::fs::write(folder.join(f), b"x").expect("write");
        if f != fresh {
            std::fs::File::options()
                .write(true)
                .open(folder.join(f))
                .expect("open")
                .set_modified(old)
                .expect("mtime");
        }
    }
    let up = s.state.uploads().expect("uploads");
    let n = up.tidy(s.state.accounts()).expect("tidy");
    assert_eq!(n, 2, "the stray upload and the part left over");
    let mut want = vec![name.clone(), fresh.to_owned(), keep.to_owned()];
    want.sort();
    assert_eq!(s.files(), want, "a recent one may be an upload under way");

    s.clock.advance(uploads::KEEP_DAYS * 86_400 - 1);
    assert_eq!(up.tidy(s.state.accounts()).expect("tidy"), 0);
    s.clock.advance(2);
    assert_eq!(up.tidy(s.state.accounts()).expect("tidy"), 1);
    assert!(!s.files().contains(&name));
    assert_eq!(
        s.get(&format!("/u/{name}")).await.status,
        StatusCode::NOT_FOUND
    );
    assert!(!s.state.accounts().upload_exists(&name).expect("db"));
}

#[tokio::test]
async fn only_an_arena_owner_uploads() {
    let s = site("owner", true, None);
    let a = s
        .send(
            Method::POST,
            "/api/me/uploads?kind=map",
            Some(&s.stranger),
            true,
            map(1),
            true,
        )
        .await;
    assert_eq!(a.status, StatusCode::FORBIDDEN, "{}", a.json());
    assert_eq!(a.json()["error"]["code"], "not_an_owner");
    // A requested arena counts, as an active one does.
    let a = s
        .send(
            Method::POST,
            "/api/me/uploads?kind=map",
            Some(&s.other),
            true,
            map(1),
            true,
        )
        .await;
    assert_eq!(a.status, StatusCode::CREATED);
    assert_eq!(s.upload("map", map(1)).await.status, StatusCode::CREATED);
}

#[tokio::test]
async fn the_site_holds_at_most_its_cap_of_uploads_in_all() {
    let s = site_with("cap", true, Some(100), 3 * 4);
    for _ in 0..3 {
        assert_eq!(s.upload("map", map(1)).await.status, StatusCode::CREATED);
    }
    let a = s
        .send(
            Method::POST,
            "/api/me/uploads?kind=map",
            Some(&s.other),
            true,
            map(1),
            true,
        )
        .await;
    assert_eq!(a.status, StatusCode::INSUFFICIENT_STORAGE, "{}", a.json());
    assert_eq!(a.json()["error"]["detail"]["limit"], "site");
    assert!(
        a.json()["error"]["message"]
            .as_str()
            .expect("msg")
            .contains("no room")
    );
}

#[tokio::test]
async fn removing_uploads_does_not_give_back_the_day_s_count() {
    let s = site("count", true, Some(1000));
    for _ in 0..uploads::PER_DAY {
        let name = s.upload("map", map(1)).await.json()["name"]
            .as_str()
            .expect("name")
            .to_owned();
        let a = s
            .send(
                Method::DELETE,
                &format!("/api/me/uploads/{name}"),
                Some(&s.session),
                true,
                Vec::new(),
                false,
            )
            .await;
        assert_eq!(a.status, StatusCode::NO_CONTENT);
    }
    let a = s.upload("map", map(1)).await;
    assert_eq!(a.status, StatusCode::TOO_MANY_REQUESTS, "{}", a.json());
    assert_eq!(a.json()["error"]["detail"]["limit"], "per_day");
    s.clock.advance(86_400);
    // A day on, and after housekeeping, the count starts again.
    s.state
        .uploads()
        .expect("uploads")
        .tidy(s.state.accounts())
        .expect("tidy");
    assert_eq!(s.upload("map", map(1)).await.status, StatusCode::CREATED);
}
