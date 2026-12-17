//! Armory files over HTTP: maps, tilesets, graphics, banners and map objects are checked from their bytes and
//! kept once per content; they are served under `/a/` on the uploads host only, as downloads;
//! shared snapshots and kept copies name the same file, and the tidy removes files nothing names.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sha2::Digest;
use site_accounts::{Accounts, ManualClock, MemoryMailer};
use site_service::ratelimit::RateLimiter;
use site_service::uploads::{self, Uploads};
use site_service::{AppState, router};
use tower::ServiceExt;

const ORIGIN: &str = "https://example.org";
const COOKIE: &str = "__Host-fsid";
const BASE: &str = "https://files.example.org/u";
const UPLOAD_HOST: &str = "files.example.org";
static NEXT: AtomicU32 = AtomicU32::new(0);

struct Site {
    dir: PathBuf,
    app: Router,
    state: AppState,
    clock: Arc<ManualClock>,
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
    headers: HeaderMap,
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
    let dir = std::env::temp_dir().join(format!("site-armory-files-{}-{n}", std::process::id()));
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
        state,
        clock,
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

    /// Keeps a file for `who`, credited to `by`, and returns the item.
    async fn keep_file(&self, who: &str, kind: &str, by: &str, body: Vec<u8>) -> Value {
        let a = self
            .put(who, &format!("kind={kind}&name=Mine&made_by={by}"), body)
            .await;
        assert_eq!(a.status, StatusCode::CREATED, "{}", a.message());
        a.json()
    }

    async fn file(&self, url: &str) -> Answer {
        let path = url
            .strip_prefix("https://files.example.org")
            .expect("upload host");
        self.send(Method::GET, path, None, Some(UPLOAD_HOST), Vec::new())
            .await
    }

    fn on_disk(&self) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(self.dir.join("uploads/armory"))
            .expect("dir")
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }
}

/// A BMP header of `w`×`h` at `bits` per pixel, with `fill` for the pixels.
fn bmp(w: u32, h: u32, bits: u16, fill: u8) -> Vec<u8> {
    let row = ((w * u32::from(bits)).div_ceil(32) * 4) as usize;
    let palette = if bits <= 8 { 4usize << bits } else { 0 };
    let offset = 14 + 40 + palette;
    let len = offset + row * h as usize;
    let mut b = Vec::with_capacity(len);
    b.extend_from_slice(b"BM");
    b.extend_from_slice(&(len as u32).to_le_bytes());
    b.extend_from_slice(&[0; 4]);
    b.extend_from_slice(&(offset as u32).to_le_bytes());
    b.extend_from_slice(&40u32.to_le_bytes());
    b.extend_from_slice(&w.to_le_bytes());
    b.extend_from_slice(&h.to_le_bytes());
    b.extend_from_slice(&1u16.to_le_bytes());
    b.extend_from_slice(&bits.to_le_bytes());
    b.resize(offset, 0);
    b.resize(len, fill);
    b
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

fn map(tiles: u32) -> Vec<u8> {
    (0..tiles)
        .flat_map(|i| ((i % 1024) | (1 << 24)).to_le_bytes())
        .collect()
}

#[tokio::test]
async fn each_kind_is_kept_and_served_only_as_a_download_from_the_upload_host() {
    let s = site(uploads::SITE_MAX);
    for (kind, body, ext) in [
        ("map", map(3), "lvl"),
        ("tileset", bmp(304, 160, 8, 1), "bmp"),
        ("banner", bmp(12, 8, 8, 1), "bmp"),
        ("graphic", png(160, 208), "png"),
    ] {
        let item = s.keep_file(&s.nova, kind, "nova", body.clone()).await;
        assert_eq!(item["kind"], kind);
        assert_eq!(item["made_by"], "Nova");
        assert_eq!(item["size"], body.len());
        let sha = sha2::Sha256::digest(&body);
        assert_eq!(item["sha256"], site_link::proto::hex(&sha));
        let url = item["url"].as_str().expect("url");
        let file = item["file"].as_str().expect("file");
        assert_eq!(url, format!("https://files.example.org/a/{file}"));
        assert!(file.ends_with(ext), "{file}");
        let got = s.file(url).await;
        assert_eq!(got.status, StatusCode::OK, "{kind}");
        assert_eq!(got.bytes, body);
        assert_eq!(
            got.headers[header::CONTENT_TYPE],
            "application/octet-stream"
        );
        assert!(
            got.headers[header::CONTENT_DISPOSITION]
                .to_str()
                .expect("disposition")
                .starts_with("attachment")
        );
        assert_eq!(
            got.headers[header::CONTENT_SECURITY_POLICY],
            "default-src 'none'; sandbox"
        );
        // Never from the site's own host, nor with a name that is not a file's.
        let site_host = s
            .send(
                Method::GET,
                &format!("/a/{file}"),
                None,
                Some("example.org"),
                Vec::new(),
            )
            .await;
        assert_eq!(site_host.status, StatusCode::NOT_FOUND);
    }
    let g = s.keep_file(&s.nova, "graphic", "Nova", png(160, 208)).await;
    assert_eq!(g["sheet"], "bombs");
    for bad in ["../../site.db", "00000000000000000000000000000000.html"] {
        let a = s
            .send(
                Method::GET,
                &format!("/a/{bad}"),
                None,
                Some(UPLOAD_HOST),
                Vec::new(),
            )
            .await;
        assert_eq!(a.status, StatusCode::NOT_FOUND, "{bad}");
    }
    let list = s
        .send(
            Method::GET,
            "/api/me/armory?kind=tileset",
            Some(&s.nova),
            None,
            Vec::new(),
        )
        .await
        .json();
    assert_eq!(list["items"].as_array().expect("items").len(), 1);
    assert!(list["items"][0]["url"].as_str().is_some());
    assert_eq!(list["limits"]["files"], 300);
    // A file is not replaced through the mode route.
    let id = list["items"][0]["id"].as_str().expect("id");
    let a = s
        .send(
            Method::PUT,
            &format!("/api/me/armory/{id}"),
            Some(&s.nova),
            None,
            json!({"format": "foundation.mode/1"})
                .to_string()
                .into_bytes(),
        )
        .await;
    assert_eq!(a.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        a.message(),
        "A file is not replaced: upload it again as a new item."
    );
}

#[tokio::test]
async fn wrong_kinds_ambiguous_sizes_and_bad_requests_are_refused_plainly() {
    let s = site(uploads::SITE_MAX);
    let a = s
        .put(&s.nova, "kind=map&name=x&made_by=Nova", bmp(304, 160, 8, 1))
        .await;
    assert_eq!(
        (a.status, a.code().as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, "wrong_kind")
    );
    assert_eq!(a.message(), "This is a tileset, not a map.");
    let a = s
        .put(&s.nova, "kind=tileset&name=x&made_by=Nova", map(4))
        .await;
    assert_eq!(a.message(), "This is a map, not a tileset.");

    let a = s
        .put(&s.nova, "kind=graphic&name=x&made_by=Nova", png(160, 16))
        .await;
    assert_eq!(a.code(), "which_sheet");
    assert!(a.message().contains("shield"), "{}", a.message());
    let a = s
        .put(
            &s.nova,
            "kind=graphic&sheet=shield&name=x&made_by=Nova",
            png(160, 16),
        )
        .await;
    assert_eq!(a.status, StatusCode::CREATED, "{}", a.message());
    assert_eq!(a.json()["sheet"], "shield");

    for (query, status) in [
        ("kind=mode&name=x&made_by=Nova", StatusCode::BAD_REQUEST),
        ("kind=map&name=x", StatusCode::BAD_REQUEST),
        (
            "kind=map&name=x&made_by=Vega",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
        (
            "kind=map&name=%20&made_by=Nova",
            StatusCode::UNPROCESSABLE_ENTITY,
        ),
    ] {
        assert_eq!(
            s.put(&s.nova, query, map(2)).await.status,
            status,
            "{query}"
        );
    }
    let a = s
        .send(
            Method::POST,
            "/api/me/armory/files?kind=map&name=x&made_by=Nova",
            None,
            None,
            map(2),
        )
        .await;
    assert_eq!(a.status, StatusCode::UNAUTHORIZED);
    // Too large for its kind.
    let a = s
        .put(&s.nova, "kind=banner&name=x&made_by=Nova", vec![0; 2049])
        .await;
    assert_eq!(
        (a.status, a.code().as_str()),
        (StatusCode::PAYLOAD_TOO_LARGE, "too_large")
    );
    let a = s
        .put(&s.nova, "kind=map&name=x&made_by=Nova", map(600_000))
        .await;
    assert_eq!(a.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(s.on_disk().len(), 1, "only the shield graphic is kept");
}

#[tokio::test]
async fn copies_share_bytes_and_the_tidy_removes_what_nothing_names() {
    let s = site(uploads::SITE_MAX);
    let tiles = bmp(304, 160, 8, 7);
    let first = s.keep_file(&s.nova, "tileset", "Nova", tiles.clone()).await;
    let again = s.keep_file(&s.nova, "tileset", "Nova", tiles.clone()).await;
    assert_eq!(first["file"], again["file"], "the same bytes are one file");
    assert_eq!(s.on_disk().len(), 1);
    let url = first["url"].as_str().expect("url").to_owned();

    let id = first["id"].as_str().expect("id");
    let shared = s
        .send(
            Method::POST,
            &format!("/api/me/armory/{id}/share"),
            Some(&s.nova),
            None,
            Vec::new(),
        )
        .await
        .json();
    let fid = shared["fid"].as_str().expect("fid");
    let listed = s
        .send(
            Method::GET,
            "/api/foundry?kind=tileset",
            None,
            None,
            Vec::new(),
        )
        .await
        .json();
    assert_eq!(listed["items"][0]["url"], url.as_str());
    let kept = s
        .send(
            Method::POST,
            &format!("/api/foundry/{fid}/keep"),
            Some(&s.vega),
            None,
            Vec::new(),
        )
        .await;
    assert_eq!(kept.status, StatusCode::CREATED, "{}", kept.message());
    assert_eq!(kept.json()["url"], url.as_str());
    assert_eq!(kept.json()["made_by"], "Nova");
    assert_eq!(s.on_disk().len(), 1, "a kept copy is not another file");

    // Removing items keeps the file while anything still names it.
    let up = s.state.uploads().expect("uploads");
    s.clock.advance(7200);
    for (who, item) in [(&s.nova, &first), (&s.nova, &again)] {
        let id = item["id"].as_str().expect("id");
        let a = s
            .send(
                Method::DELETE,
                &format!("/api/me/armory/{id}"),
                Some(who),
                None,
                Vec::new(),
            )
            .await;
        assert_eq!(a.status, StatusCode::NO_CONTENT);
        assert_eq!(up.tidy(s.state.accounts()).expect("tidy"), 0);
        assert_eq!(
            s.file(&url).await.status,
            StatusCode::OK,
            "Vega's copy names it"
        );
    }
    let copy = kept.json()["id"].as_str().expect("id").to_owned();
    let a = s
        .send(
            Method::DELETE,
            &format!("/api/me/armory/{copy}"),
            Some(&s.vega),
            None,
            Vec::new(),
        )
        .await;
    assert_eq!(a.status, StatusCode::NO_CONTENT);
    assert_eq!(
        s.file(&url).await.status,
        StatusCode::NOT_FOUND,
        "nothing names it"
    );

    // A stray no record knows goes too, once it is an hour old; a fresh one may be under way.
    let folder = s.dir.join("uploads/armory");
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(7200);
    for f in [
        "fedcba9876543210fedcba9876543210.png",
        ".part-x.bmp",
        "notes.txt",
    ] {
        std::fs::write(folder.join(f), b"x").expect("write");
        std::fs::File::options()
            .write(true)
            .open(folder.join(f))
            .expect("open")
            .set_modified(old)
            .expect("mtime");
    }
    std::fs::write(folder.join("11111111111111111111111111111111.bmp"), b"x").expect("write");
    assert_eq!(
        up.tidy(s.state.accounts()).expect("tidy"),
        3,
        "the file, the stray, the part"
    );
    assert_eq!(
        s.on_disk(),
        vec![
            "11111111111111111111111111111111.bmp".to_string(),
            "notes.txt".to_string()
        ]
    );
}

#[tokio::test]
async fn armory_files_count_against_the_site_cap_with_owner_uploads() {
    let tileset = bmp(304, 160, 8, 1).len() as i64;
    let s = site(tileset + 100);
    s.keep_file(&s.nova, "tileset", "Nova", bmp(304, 160, 8, 1))
        .await;
    // The same bytes again take no more room.
    s.keep_file(&s.vega, "tileset", "Vega", bmp(304, 160, 8, 1))
        .await;
    let a = s
        .put(
            &s.vega,
            "kind=tileset&name=x&made_by=Vega",
            bmp(304, 160, 8, 2),
        )
        .await;
    assert_eq!(
        a.status,
        StatusCode::INSUFFICIENT_STORAGE,
        "{}",
        a.message()
    );
    assert_eq!(s.on_disk().len(), 1, "nothing is left behind");
}

/// Checks `a` is `bytes` as the download `/a/` gives.
fn assert_download(a: &Answer, bytes: &[u8], what: &str) {
    assert_eq!(a.status, StatusCode::OK, "{what}: {}", a.message());
    assert_eq!(a.bytes, bytes, "{what}");
    assert_eq!(
        a.headers[header::CONTENT_TYPE],
        "application/octet-stream",
        "{what}"
    );
    assert!(
        a.headers[header::CONTENT_DISPOSITION]
            .to_str()
            .expect("disposition")
            .starts_with("attachment"),
        "{what}"
    );
    assert_eq!(
        a.headers[header::X_CONTENT_TYPE_OPTIONS],
        "nosniff",
        "{what}"
    );
    assert_eq!(
        a.headers[header::CONTENT_SECURITY_POLICY],
        "default-src 'none'; sandbox",
        "{what}"
    );
}

#[tokio::test]
async fn a_file_s_bytes_are_read_on_the_site_s_own_origin_by_its_owner_and_while_shared() {
    let s = site(uploads::SITE_MAX);
    let body = map(5);
    let item = s.keep_file(&s.nova, "map", "nova", body.clone()).await;
    let id = item["id"].as_str().expect("id").to_owned();
    let own = format!("/api/me/armory/{id}/file");

    // The owner's route: the same bytes and headers as /a/ on the uploads host.
    let a = s
        .send(Method::GET, &own, Some(&s.nova), None, Vec::new())
        .await;
    assert_download(&a, &body, "own");
    let at_a = s.file(item["url"].as_str().expect("url")).await;
    assert_eq!(at_a.bytes, a.bytes);
    // Another account, no session, an unknown id and a game mode.
    let a = s
        .send(Method::GET, &own, Some(&s.vega), None, Vec::new())
        .await;
    assert_eq!(
        (a.status, a.code().as_str()),
        (StatusCode::NOT_FOUND, "no_such_item")
    );
    let a = s.send(Method::GET, &own, None, None, Vec::new()).await;
    assert_eq!(a.status, StatusCode::UNAUTHORIZED);
    let a = s
        .send(
            Method::GET,
            "/api/me/armory/AAAAAAAAAAAAAAAA/file",
            Some(&s.nova),
            None,
            Vec::new(),
        )
        .await;
    assert_eq!(
        (a.status, a.code().as_str()),
        (StatusCode::NOT_FOUND, "no_such_item")
    );
    let mode = json!({"format": "foundation.mode/1", "name": "Duel", "made_by": "Nova",
        "feature": {"id": "foundation.duel", "version": "0.2.0"}, "settings": {"rounds": 3}});
    let m = s
        .send(
            Method::POST,
            "/api/me/armory",
            Some(&s.nova),
            None,
            mode.to_string().into_bytes(),
        )
        .await;
    assert_eq!(m.status, StatusCode::CREATED, "{}", m.message());
    let mid = m.json()["id"].as_str().expect("id").to_owned();
    let a = s
        .send(
            Method::GET,
            &format!("/api/me/armory/{mid}/file"),
            Some(&s.nova),
            None,
            Vec::new(),
        )
        .await;
    assert_eq!(
        (a.status, a.code().as_str()),
        (StatusCode::NOT_FOUND, "no_such_item")
    );

    // The Foundry's route: public while the file is shared.
    let share = |item: &str| format!("/api/me/armory/{item}/share");
    let shared = s
        .send(Method::POST, &share(&id), Some(&s.nova), None, Vec::new())
        .await;
    assert_eq!(shared.status, StatusCode::OK, "{}", shared.message());
    let fid = shared.json()["fid"].as_str().expect("fid").to_owned();
    let public = format!("/api/foundry/{fid}/file");
    let a = s.send(Method::GET, &public, None, None, Vec::new()).await;
    assert_download(&a, &body, "shared");
    let a = s
        .send(
            Method::GET,
            "/api/foundry/AAAAAAAAAAAAAAAA/file",
            None,
            None,
            Vec::new(),
        )
        .await;
    assert_eq!(
        (a.status, a.code().as_str()),
        (StatusCode::NOT_FOUND, "not_shared")
    );
    let ms = s
        .send(Method::POST, &share(&mid), Some(&s.nova), None, Vec::new())
        .await;
    assert_eq!(ms.status, StatusCode::OK, "{}", ms.message());
    let mfid = ms.json()["fid"].as_str().expect("fid").to_owned();
    let a = s
        .send(
            Method::GET,
            &format!("/api/foundry/{mfid}/file"),
            None,
            None,
            Vec::new(),
        )
        .await;
    assert_eq!(
        (a.status, a.code().as_str()),
        (StatusCode::NOT_FOUND, "not_shared"),
        "a game mode"
    );

    // Under review (three open reports) it is hidden; shared again and taken down, it is gone.
    let accounts = s.state.accounts();
    for (i, name) in ["Orion", "Lyra", "Rhea"].into_iter().enumerate() {
        let t = accounts
            .sign_up_without_email(name, &format!("long password {i}"))
            .expect("sign up")
            .token;
        let who = accounts.account_for_session(&t).expect("account").id;
        accounts.report(who, &fid, "spam", "").expect("report");
    }
    let a = s.send(Method::GET, &public, None, None, Vec::new()).await;
    assert_eq!(
        (a.status, a.code().as_str()),
        (StatusCode::NOT_FOUND, "not_shared"),
        "under review"
    );
    let unshared = s
        .send(Method::DELETE, &share(&id), Some(&s.nova), None, Vec::new())
        .await;
    assert_eq!(unshared.status, StatusCode::NO_CONTENT);
    let a = s.send(Method::GET, &public, None, None, Vec::new()).await;
    assert_eq!(
        (a.status, a.code().as_str()),
        (StatusCode::NOT_FOUND, "not_shared"),
        "unshared"
    );
    let again = s
        .send(Method::POST, &share(&id), Some(&s.nova), None, Vec::new())
        .await;
    assert_eq!(again.status, StatusCode::OK, "{}", again.message());
    let fid = again.json()["fid"].as_str().expect("fid").to_owned();
    let public = format!("/api/foundry/{fid}/file");
    let a = s.send(Method::GET, &public, None, None, Vec::new()).await;
    assert_download(&a, &body, "shared again");
    let staff = accounts.account_for_session(&s.vega).expect("vega").id;
    accounts
        .take_down(staff, &fid, "Not theirs to share.", false)
        .expect("take down");
    let a = s.send(Method::GET, &public, None, None, Vec::new()).await;
    assert_eq!(
        (a.status, a.code().as_str()),
        (StatusCode::NOT_FOUND, "not_shared"),
        "taken down"
    );
    // The owner still reads their own.
    let a = s
        .send(Method::GET, &own, Some(&s.nova), None, Vec::new())
        .await;
    assert_download(&a, &body, "own, after the takedown");
}

#[tokio::test]
async fn any_item_is_renamed_and_a_shared_snapshot_keeps_its_name_until_shared_again() {
    let s = site(uploads::SITE_MAX);
    let item = s.keep_file(&s.nova, "map", "nova", map(2)).await;
    let id = item["id"].as_str().expect("id").to_owned();
    let path = format!("/api/me/armory/{id}");
    let rename = |name: &str| json!({ "name": name }).to_string().into_bytes();
    let shared = s
        .send(
            Method::POST,
            &format!("{path}/share"),
            Some(&s.nova),
            None,
            Vec::new(),
        )
        .await;
    let fid = shared.json()["fid"].as_str().expect("fid").to_owned();

    let a = s
        .send(
            Method::PATCH,
            &path,
            Some(&s.nova),
            None,
            rename("  Pit, new  "),
        )
        .await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.message());
    assert_eq!(a.json()["name"], "Pit, new");
    assert_eq!(a.json()["file"], item["file"], "the same file");
    let snap = s
        .send(
            Method::GET,
            &format!("/api/foundry/{fid}"),
            None,
            None,
            Vec::new(),
        )
        .await;
    assert_eq!(snap.json()["name"], "Mine", "the snapshot keeps its name");

    // A game mode's JSON gets the new name too.
    let mode = json!({"format": "foundation.mode/1", "name": "Duel", "made_by": "Nova",
        "feature": {"id": "foundation.duel", "version": "0.2.0"}, "settings": {"rounds": 3}});
    let m = s
        .send(
            Method::POST,
            "/api/me/armory",
            Some(&s.nova),
            None,
            mode.to_string().into_bytes(),
        )
        .await;
    let mid = m.json()["id"].as_str().expect("id").to_owned();
    let a = s
        .send(
            Method::PATCH,
            &format!("/api/me/armory/{mid}"),
            Some(&s.nova),
            None,
            rename("Duel, best of five"),
        )
        .await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.message());
    assert_eq!(a.json()["name"], "Duel, best of five");
    let read = s
        .send(
            Method::GET,
            &format!("/api/me/armory/{mid}"),
            Some(&s.nova),
            None,
            Vec::new(),
        )
        .await;
    assert_eq!(read.json()["name"], "Duel, best of five");
    assert_eq!(
        read.json()["mode"]["name"],
        "Duel, best of five",
        "{}",
        read.json()
    );
    assert_eq!(read.json()["mode"]["settings"], json!({"rounds": 3}));

    // Bad names, someone else's item, an unknown member.
    for bad in ["", "   ", &"x".repeat(49), "tab\there"] {
        let a = s
            .send(Method::PATCH, &path, Some(&s.nova), None, rename(bad))
            .await;
        assert_eq!(
            (a.status, a.code().as_str()),
            (StatusCode::UNPROCESSABLE_ENTITY, "invalid_item"),
            "{bad:?}"
        );
    }
    let a = s
        .send(
            Method::PATCH,
            &path,
            Some(&s.vega),
            None,
            rename("Mine now"),
        )
        .await;
    assert_eq!(
        (a.status, a.code().as_str()),
        (StatusCode::NOT_FOUND, "no_such_item")
    );
    let a = s
        .send(
            Method::PATCH,
            &path,
            Some(&s.nova),
            None,
            br#"{"name": "A", "kind": "map"}"#.to_vec(),
        )
        .await;
    assert_eq!(a.status, StatusCode::BAD_REQUEST);
}

/// `s` with everything but unreserved characters percent-encoded, for a query value.
fn enc(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

#[tokio::test]
async fn a_credit_is_kept_shared_and_copied_with_the_file() {
    let s = site(uploads::SITE_MAX);
    let credit = r#"{"provider":"pixellab","model":"pixflux","prompt":"  a red interceptor, top down  ","made_at":1799999000,"source":"prompt"}"#;
    let a = s
        .put(
            &s.nova,
            &format!("kind=graphic&name=Red&made_by=Nova&credit={}", enc(credit)),
            png(160, 208),
        )
        .await;
    assert_eq!(a.status, StatusCode::CREATED, "{}", a.message());
    let want = json!({
        "provider": "pixellab",
        "model": "pixflux",
        "prompt": "a red interceptor, top down",
        "made_at": 1799999000,
        "source": "prompt",
    });
    assert_eq!(a.json()["credit"], want, "kept, the prompt trimmed");
    let id = a.json()["id"].as_str().expect("id").to_owned();
    let read = s
        .send(
            Method::GET,
            &format!("/api/me/armory/{id}"),
            Some(&s.nova),
            None,
            Vec::new(),
        )
        .await
        .json();
    assert_eq!(read["credit"], want, "read back");
    // A rename keeps it.
    let renamed = s
        .send(
            Method::PATCH,
            &format!("/api/me/armory/{id}"),
            Some(&s.nova),
            None,
            br#"{"name":"Redder"}"#.to_vec(),
        )
        .await
        .json();
    assert_eq!(renamed["credit"], want);
    // The shared snapshot and a kept copy carry it.
    let shared = s
        .send(
            Method::POST,
            &format!("/api/me/armory/{id}/share"),
            Some(&s.nova),
            None,
            Vec::new(),
        )
        .await;
    assert_eq!(shared.status, StatusCode::OK, "{}", shared.message());
    let fid = shared.json()["fid"].as_str().expect("fid").to_owned();
    let listed = s
        .send(
            Method::GET,
            "/api/foundry?kind=graphic",
            None,
            None,
            Vec::new(),
        )
        .await
        .json();
    assert_eq!(listed["items"][0]["credit"], want);
    let kept = s
        .send(
            Method::POST,
            &format!("/api/foundry/{fid}/keep"),
            Some(&s.vega),
            None,
            Vec::new(),
        )
        .await;
    assert_eq!(kept.status, StatusCode::CREATED, "{}", kept.message());
    assert_eq!(kept.json()["credit"], want);
    // Without a credit, an item says nothing of how it was made.
    let plain = s
        .keep_file(&s.nova, "banner", "Nova", bmp(12, 8, 8, 3))
        .await;
    assert!(plain.get("credit").is_none());
}

#[tokio::test]
async fn a_bad_credit_is_refused_before_the_upload_is_read() {
    let s = site(uploads::SITE_MAX);
    let long = format!(r#"{{"source":"picture","prompt":"{}"}}"#, "x".repeat(501));
    for (credit, why) in [
        ("not json", "A credit is a JSON object"),
        (r#"{"provider":"pixellab"}"#, "A credit is a JSON object"),
        (r#"{"source":"magic"}"#, "A credit is a JSON object"),
        (
            r#"{"source":"picture","colour":"red"}"#,
            "A credit is a JSON object",
        ),
        (r#"{"source":"prompt"}"#, "names the provider"),
        (
            r#"{"source":"model","provider":"Tripo 3D"}"#,
            "provider is 1 to 32",
        ),
        (long.as_str(), "at most 500 characters"),
        (r#"{"source":"procedural","made_at":-1}"#, "Unix time"),
    ] {
        let a = s
            .put(
                &s.nova,
                &format!("kind=graphic&name=Red&made_by=Nova&credit={}", enc(credit)),
                png(160, 208),
            )
            .await;
        assert_eq!(a.status, StatusCode::UNPROCESSABLE_ENTITY, "{credit}");
        assert_eq!(a.code(), "invalid_item", "{credit}");
        assert!(a.message().contains(why), "{credit}: {}", a.message());
    }
    // Exactly 500 characters is fine, and a procedural credit needs no provider.
    let ok = format!(
        r#"{{"source":"procedural","prompt":"{}"}}"#,
        "x".repeat(500)
    );
    let a = s
        .put(
            &s.nova,
            &format!("kind=graphic&name=Red&made_by=Nova&credit={}", enc(&ok)),
            png(160, 208),
        )
        .await;
    assert_eq!(a.status, StatusCode::CREATED, "{}", a.message());
    assert!(s.on_disk().len() == 1, "nothing refused was written");
}

#[tokio::test]
async fn a_level_file_can_be_read_and_shared() {
    let s = site(uploads::SITE_MAX);
    let body = lvz();
    let item = s.keep_file(&s.nova, "lvz", "Nova", body.clone()).await;
    assert_eq!(item["kind"], "lvz");
    assert!(item["file"].as_str().expect("file").ends_with(".lvz"));
    let id = item["id"].as_str().expect("id");
    let own = format!("/api/me/armory/{id}/file");
    let a = s
        .send(Method::GET, &own, Some(&s.nova), None, Vec::new())
        .await;
    assert_download(&a, &body, "own");
    let share = format!("/api/me/armory/{id}/share");
    let a = s
        .send(Method::POST, &share, Some(&s.nova), None, Vec::new())
        .await;
    assert!(a.json()["fid"].is_string());
    let a = s
        .send(Method::GET, "/api/foundry?kind=lvz", None, None, Vec::new())
        .await;
    assert_eq!(a.json()["items"][0]["url"], item["url"]);
}

fn lvz() -> Vec<u8> {
    // One section containing the zlib stream for "hello".
    let packed = b"\x78\x9c\xcb\x48\xcd\xc9\xc9\x07\x00\x06\x2c\x02\x15";
    let mut b = b"CONT".to_vec();
    b.extend(1u32.to_le_bytes());
    b.extend(b"CONT");
    b.extend(5u32.to_le_bytes());
    b.extend(0u32.to_le_bytes());
    b.extend((packed.len() as u32).to_le_bytes());
    b.extend(b"a.txt\0");
    b.extend(packed);
    b
}

#[tokio::test]
async fn a_level_file_must_end_exactly_and_fit_the_zone_limit() {
    let s = site(uploads::SITE_MAX);
    let q = "kind=lvz&name=Mine&made_by=Nova";
    let empty = s.put(&s.nova, q, Vec::new()).await;
    assert_eq!(empty.status, StatusCode::BAD_REQUEST);
    let mut extra = lvz();
    extra.push(0);
    let mut short = lvz();
    short.pop();
    for body in [extra, short] {
        let a = s.put(&s.nova, q, body).await;
        assert_eq!(a.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(a.code(), "invalid_file");
    }
    let a = s.put(&s.nova, q, vec![0; uploads::FILE_MAX + 1]).await;
    assert_eq!(a.status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(a.code(), "too_large");
}

#[tokio::test]
async fn a_body_over_the_asking_kind_s_limit_is_refused_before_it_is_stored() {
    let s = site(uploads::SITE_MAX);
    // 5 MiB is past a map's 2 MiB, though well under the level file's: refused from the
    // length alone, before anything is written.
    let a = s
        .put(
            &s.nova,
            "kind=map&name=x&made_by=Nova",
            vec![0; 5 * 1024 * 1024],
        )
        .await;
    assert_eq!(
        (a.status, a.code().as_str()),
        (StatusCode::PAYLOAD_TOO_LARGE, "too_large")
    );
    assert_eq!(a.message(), "A map may be at most 2 MiB.");
    assert_eq!(s.on_disk().len(), 0, "nothing was stored");
}

#[tokio::test]
async fn a_level_file_sent_as_another_kind_is_refused_as_wrong_kind() {
    let s = site(uploads::SITE_MAX);
    let a = s.put(&s.nova, "kind=map&name=x&made_by=Nova", lvz()).await;
    assert_eq!(
        (a.status, a.code().as_str()),
        (StatusCode::UNPROCESSABLE_ENTITY, "wrong_kind")
    );
    assert_eq!(a.message(), "This is a level file, not a map.");
    assert_eq!(s.on_disk().len(), 0, "nothing was stored");
}

#[tokio::test]
async fn a_map_object_is_any_image_up_to_1024_and_1_mib() {
    let s = site(uploads::SITE_MAX);
    let item = s.keep_file(&s.nova, "mapobject", "Nova", png(48, 64)).await;
    assert_eq!(item["kind"], "mapobject");
    assert!(item["file"].as_str().expect("file").ends_with(".png"));
    let item = s
        .keep_file(&s.nova, "mapobject", "Nova", bmp(37, 5, 24, 9))
        .await;
    assert!(item["file"].as_str().expect("file").ends_with(".bmp"));
    let big = s
        .put(
            &s.nova,
            "kind=mapobject&name=Big&made_by=Nova",
            png(2048, 16),
        )
        .await;
    assert_eq!(big.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(big.code(), "invalid_file");
    assert_eq!(
        big.message(),
        "A map object is at most 1024×1024; this image is 2048×16."
    );
    // 1 MiB and a byte: refused from its length before it is read.
    let heavy = bmp(1000, 350, 24, 1);
    assert!(heavy.len() > 1024 * 1024);
    let a = s
        .put(&s.nova, "kind=mapobject&name=Heavy&made_by=Nova", heavy)
        .await;
    assert_eq!(a.status, StatusCode::PAYLOAD_TOO_LARGE);
    let list = s
        .send(
            Method::GET,
            "/api/me/armory?kind=mapobject",
            Some(&s.nova),
            None,
            Vec::new(),
        )
        .await
        .json();
    assert_eq!(list["items"].as_array().expect("items").len(), 2);
    assert_eq!(list["limits"]["file_max"]["mapobject"], 1024 * 1024);
    assert_eq!(list["limits"]["prompt_chars"], 500);
}

#[tokio::test]
async fn a_provider_the_site_blocks_is_kept_but_not_shared() {
    let s = site(uploads::SITE_MAX);
    s.state.accounts().set_share_blocked(vec!["acme".into()]);
    let keep = |provider: &'static str| {
        let credit = format!(r#"{{"provider":"{provider}","source":"prompt"}}"#);
        let s = &s;
        async move {
            let a = s
                .put(
                    &s.nova,
                    &format!(
                        "kind=mapobject&name=Beacon&made_by=Nova&credit={}",
                        enc(&credit)
                    ),
                    png(32, 32 + provider.len() as u32),
                )
                .await;
            assert_eq!(a.status, StatusCode::CREATED, "{}", a.message());
            a.json()["id"].as_str().expect("id").to_owned()
        }
    };
    let blocked = keep("acme").await;
    let a = s
        .send(
            Method::POST,
            &format!("/api/me/armory/{blocked}/share"),
            Some(&s.nova),
            None,
            Vec::new(),
        )
        .await;
    assert_eq!(a.status, StatusCode::CONFLICT);
    assert_eq!(a.code(), "provider_terms");
    assert!(a.message().contains("acme"), "{}", a.message());
    // Others share as before, Tripo among them.
    let fine = keep("tripo").await;
    let a = s
        .send(
            Method::POST,
            &format!("/api/me/armory/{fine}/share"),
            Some(&s.nova),
            None,
            Vec::new(),
        )
        .await;
    assert_eq!(a.status, StatusCode::OK, "{}", a.message());
}

#[tokio::test]
async fn the_hud_sheets_and_energy_digits_are_kept_as_graphics() {
    let s = site(uploads::SITE_MAX);
    for (body, sheet, ext) in [
        (png(160, 24), "engyfont", "png"),
        (bmp(384, 192, 8, 2), "tallfont", "bmp"),
        (png(232, 28), "hlthbar", "png"),
        (png(234, 144), "icons", "png"),
        (png(132, 26), "icondoor", "png"),
        (png(128, 40), "colors", "png"),
    ] {
        let item = s.keep_file(&s.nova, "graphic", "Nova", body).await;
        assert_eq!(item["sheet"], sheet);
        assert!(
            item["file"].as_str().expect("file").ends_with(ext),
            "{sheet}"
        );
    }
}
