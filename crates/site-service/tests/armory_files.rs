//! Armory files over HTTP: maps, tilesets, graphics and banners are checked from their bytes and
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
