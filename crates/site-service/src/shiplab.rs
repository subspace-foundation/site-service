//! Ship Lab jobs. Only the site supplies the worker's account id.
use crate::{
    ApiError, ApiResult, AppState, armory, not_found, ratelimit::Scope, session_account, take_all,
};
use axum::Json;
use axum::body::{Body, to_bytes};
use axum::extract::{Path, Query, State, rejection::JsonRejection};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use futures_util::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// The largest worker reply read.
const MAX: usize = 20 * 1024 * 1024;
/// The largest job sent to the worker, as the worker's README gives its limits for `POST /jobs`: a
/// `render` job carries a model of up to 20 MiB as base64, with 64 KiB for its other fields.
const RENDER_JOB_MAX: usize = (20 * 1024 * 1024usize).div_ceil(3) * 4 + 64 * 1024;
/// The largest job of any other kind.
const JOB_MAX: usize = 3 * 1024 * 1024;
type Reply = (StatusCode, Vec<u8>);
pub(crate) type Worker =
    Arc<dyn Fn(String, Option<Value>) -> BoxFuture<'static, Option<Reply>> + Send + Sync>;

impl AppState {
    /// Supplies an in-process Ship Lab worker. A body means POST, otherwise GET.
    pub fn with_shiplab_worker<F, Fut>(mut self, f: F) -> Self
    where
        F: Fn(String, Option<Value>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = (StatusCode, Vec<u8>)> + Send + 'static,
    {
        Arc::get_mut(&mut self.0)
            .expect("set worker before cloning")
            .shiplab = Some(Arc::new(move |path, body| {
            let reply = f(path, body);
            Box::pin(async move { Some(reply.await) })
        }));
        self
    }
}

/// Private HTTP origin, one length-delimited reply per connection.
pub(crate) fn http_worker(url: String) -> Option<Worker> {
    let uri: Uri = url.parse().ok()?;
    if uri.scheme_str() != Some("http") || uri.path() != "/" || uri.query().is_some() {
        return None;
    }
    let host = uri.host()?.to_owned();
    let port = uri.port_u16().unwrap_or(80);
    // `Uri::host()` keeps the brackets of an IPv6 literal; connect to the bare address.
    let addr = host
        .strip_prefix('[')
        .and_then(|h| h.strip_suffix(']'))
        .unwrap_or(host.as_str())
        .to_owned();
    Some(Arc::new(move |path, body| {
        let host = host.clone();
        let addr = addr.clone();
        Box::pin(async move {
            let mut socket = TcpStream::connect((addr.as_str(), port)).await.ok()?;
            let method = if body.is_some() { "POST" } else { "GET" };
            let data = body.map(|v| v.to_string()).unwrap_or_default();
            let head = format!(
                "{method} {path} HTTP/1.0\r\nHost: {host}:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                data.len()
            );
            socket.write_all(head.as_bytes()).await.ok()?;
            socket.write_all(data.as_bytes()).await.ok()?;
            let mut raw = Vec::new();
            socket
                .take((MAX + 8192) as u64)
                .read_to_end(&mut raw)
                .await
                .ok()?;
            let end = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
            let mut lines = std::str::from_utf8(&raw[..end]).ok()?.lines();
            let status = lines.next()?.split_whitespace().nth(1)?.parse().ok()?;
            let len: usize = lines
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.eq_ignore_ascii_case("content-length")
                        .then_some(value.trim())
                })?
                .parse()
                .ok()?;
            let bytes = raw.split_off(end + 4);
            (len == bytes.len() && len <= MAX).then_some((status, bytes))
        })
    }))
}

fn unavailable() -> ApiError {
    ApiError::new(
        StatusCode::BAD_GATEWAY,
        "worker_error",
        "Ship Lab is unavailable.",
    )
}
async fn request(st: &AppState, path: String, body: Option<Value>) -> ApiResult<Reply> {
    let worker = st.0.shiplab.as_ref().ok_or_else(unavailable)?;
    let (status, bytes) = tokio::time::timeout(Duration::from_secs(30), worker(path, body))
        .await
        .ok()
        .flatten()
        .ok_or_else(unavailable)?;
    if status == StatusCode::NOT_FOUND {
        return Err(not_found().await);
    }
    if status.is_client_error() {
        return Err(ApiError::new(
            status,
            "job_refused",
            "Ship Lab refused this request.",
        ));
    }
    if !status.is_success() {
        return Err(unavailable());
    }
    Ok((status, bytes))
}
fn decode(bytes: &[u8]) -> ApiResult<Value> {
    serde_json::from_slice(bytes).map_err(|_| unavailable())
}

/// What the site can do with the worker, from the worker's `/health` (`{ok, kinds, providers:
/// {pixellab, tripo, blender}}`): `render` when it makes `render` jobs and Blender runs, `prompt`
/// when it makes `ship` jobs and PixelLab is set up, `tripo` when it makes `tripo` jobs and both
/// Tripo and Blender are set up. Any other shape is a worker error.
pub(crate) async fn status(State(st): State<AppState>) -> ApiResult<Json<Value>> {
    let (_, bytes) = request(&st, "/health".into(), None).await?;
    let health = decode(&bytes)?;
    if health["ok"] != true {
        return Err(unavailable());
    }
    let kinds = health["kinds"].as_array().ok_or_else(unavailable)?;
    let makes = |kind: &str| kinds.iter().any(|k| k == kind);
    let set_up = |provider: &str| {
        health["providers"][provider]
            .as_bool()
            .ok_or_else(unavailable)
    };
    let (pixellab, tripo, blender) = (set_up("pixellab")?, set_up("tripo")?, set_up("blender")?);
    Ok(Json(json!({
        "render": makes("render") && blender,
        "prompt": makes("ship") && pixellab,
        "tripo": makes("tripo") && tripo && blender,
    })))
}

fn too_large(message: &'static str) -> ApiError {
    ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "too_large", message)
}

/// The length of a job as the worker is sent it.
fn sent_len(job: &Value) -> usize {
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0 += b.len();
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    serde_json::to_writer(&mut count, job).expect("a JSON value serializes");
    count.0
}

fn origin(headers: &HeaderMap) -> ApiResult<()> {
    // The router guard checks the value when present.
    if !headers.contains_key(header::ORIGIN) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "bad_origin",
            "A site Origin is required.",
        ));
    }
    Ok(())
}

pub(crate) async fn create(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Body,
) -> ApiResult<(StatusCode, Json<Value>)> {
    let account = session_account(&st, &headers).await?;
    origin(&headers)?;
    const RENDER_TOO_LARGE: &str = "A render job is at most 26.7 MiB as sent: a model of up to 20 MiB, as base64, and its options.";
    const TOO_LARGE: &str = "A job is at most 3 MiB, or a render job 26.7 MiB.";
    let bytes = to_bytes(body, RENDER_JOB_MAX)
        .await
        .map_err(|_| too_large(TOO_LARGE))?;
    let mut job: Value = serde_json::from_slice(&bytes)
        .map_err(|_| ApiError::bad_request_text("Expected a JSON job."))?;
    let (kind, scope) = match job["kind"].as_str() {
        Some("render") => ("render", Scope::ShipLabRender),
        Some("front") => ("front", Scope::ShipLabTweak),
        Some("turn") => ("turn", Scope::ShipLabTweak),
        Some("graphic")
            if matches!(
                job["mode"].as_str(),
                Some("procedural" | "picture" | "random")
            ) =>
        {
            ("graphic", Scope::ShipLabTweak)
        }
        _ => return Err(not_found().await),
    };
    job["account_id"] = account.id.into();
    // The worker takes a body's limit from the kind in its address, so it reads a large render
    // only when the address names it; the size it checks is the job as sent, account id included.
    let (max, message) = if kind == "render" {
        (RENDER_JOB_MAX, RENDER_TOO_LARGE)
    } else {
        (JOB_MAX, "A job is at most 3 MiB.")
    };
    if sent_len(&job) > max {
        return Err(too_large(message));
    }
    take_all(&st, &[(scope, &account.id.to_string())])?;
    let (code, bytes) = request(&st, format!("/jobs?kind={kind}"), Some(job)).await?;
    Ok((code, Json(decode(&bytes)?)))
}

async fn owned(st: &AppState, account: i64, id: &str) -> ApiResult<Value> {
    if id.len() > 128
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(not_found().await);
    }
    let (_, bytes) = request(st, format!("/jobs/{id}"), None).await?;
    let mut job = decode(&bytes)?;
    if job["account_id"] != account {
        return Err(not_found().await);
    }
    job.as_object_mut()
        .ok_or_else(unavailable)?
        .remove("account_id");
    Ok(job)
}

pub(crate) async fn get(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    let account = session_account(&st, &headers).await?;
    Ok(Json(owned(&st, account.id, &id).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Keep {
    name: String,
    made_by: String,
    sheet: Option<String>,
}

pub(crate) async fn keep(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
    body: Result<Json<Keep>, JsonRejection>,
) -> ApiResult<Response> {
    let account = session_account(&st, &headers).await?.id;
    origin(&headers)?;
    let Json(k) = body.map_err(ApiError::bad_request)?;
    // Finish the keep or release its claim even if the client disconnects.
    tokio::spawn(async move {
        let key = id.clone();
        if !crate::run(&st, move |a| a.claim_shiplab_job(account, &key)).await? {
            return Ok(
                (StatusCode::CONFLICT, Json(json!({"error":"already_kept"}))).into_response(),
            );
        }
        let result = keep_claimed(st.clone(), headers, account, &id, k).await;
        if result.is_err() {
            crate::run(&st, move |a| a.release_shiplab_job(account, &id)).await?;
        }
        result
    })
    .await
    .map_err(|_| ApiError::internal())?
}

async fn keep_claimed(
    st: AppState,
    mut headers: HeaderMap,
    account: i64,
    id: &str,
    k: Keep,
) -> ApiResult<Response> {
    let job = owned(&st, account, id).await?;
    if !job["credit"].is_object() {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "not_ready",
            "This job has no result yet.",
        ));
    }
    let sheet = if job["kind"] == "graphic" {
        job["sheet"].as_str().ok_or_else(unavailable)?
    } else {
        k.sheet
            .as_deref()
            .filter(|s| matches!(s.as_bytes(), [b's', b'h', b'i', b'p', b'1'..=b'8']))
            .ok_or_else(|| ApiError::bad_request_text("Choose ship1 through ship8."))?
    };
    // Reuse the Armory upload's credit, sheet, quota and storage checks.
    let query = serde_json::from_value(json!({
        "kind":"graphic", "name":k.name, "made_by":k.made_by,
        "sheet":sheet, "credit":job["credit"].to_string()
    }))
    .map_err(|_| ApiError::internal())?;
    let (_, file) = request(&st, format!("/jobs/{id}/file"), None).await?;
    headers.remove(header::CONTENT_LENGTH);
    armory::upload_file(State(st), headers, Ok(Query(query)), Body::from(file)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;

    const HEALTH: &str = concat!(
        "HTTP/1.0 200 OK\r\n",
        "Content-Type: application/json\r\n",
        "Content-Length: 11\r\n",
        "Connection: close\r\n",
        "\r\n",
        "{\"ok\":true}"
    );

    /// Answers one request on the listener with `reply`, then closes. Returns the port and the
    /// handle of the server task, which ends with the request head the worker sent.
    async fn serve_once(listener: TcpListener, reply: &[u8]) -> (u16, JoinHandle<String>) {
        let port = listener.local_addr().unwrap().port();
        let reply = reply.to_vec();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 256];
            let (head, end) = loop {
                if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    break (buf[..i].to_vec(), i);
                }
                let n = socket.read(&mut chunk).await.unwrap();
                assert!(n > 0, "the client hung up");
                buf.extend_from_slice(&chunk[..n]);
            };
            let head = String::from_utf8(head).unwrap();
            let len: usize = head
                .lines()
                .skip(1)
                .find_map(|line| {
                    let (key, value) = line.split_once(':')?;
                    key.eq_ignore_ascii_case("content-length")
                        .then_some(value.trim())
                })
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            while buf.len() < end + 4 + len {
                let n = socket.read(&mut chunk).await.unwrap();
                assert!(n > 0, "the client hung up");
                buf.extend_from_slice(&chunk[..n]);
            }
            socket.write_all(&reply).await.unwrap();
            socket.shutdown().await.unwrap();
            head
        });
        (port, server)
    }

    #[tokio::test]
    async fn an_ipv4_url_reaches_the_worker() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (port, server) = serve_once(listener, HEALTH.as_bytes()).await;
        let worker = http_worker(format!("http://127.0.0.1:{port}/")).unwrap();
        let (status, bytes) = worker("/health".to_owned(), None).await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(bytes, br#"{"ok":true}"#);
        let head = server.await.unwrap();
        assert!(head.contains(&format!("Host: 127.0.0.1:{port}")));
    }

    #[tokio::test]
    async fn an_ipv6_url_reaches_the_worker() {
        let Ok(listener) = TcpListener::bind("[::1]:0").await else {
            eprintln!("note: [::1] cannot be bound here; skipping the IPv6 check");
            return;
        };
        let (port, server) = serve_once(listener, HEALTH.as_bytes()).await;
        let worker = http_worker(format!("http://[::1]:{port}/")).unwrap();
        let (status, bytes) = worker("/health".to_owned(), None).await.unwrap();
        assert_eq!(status, StatusCode::OK);
        assert_eq!(bytes, br#"{"ok":true}"#);
        let head = server.await.unwrap();
        assert!(head.contains(&format!("Host: [::1]:{port}")));
    }

    #[tokio::test]
    async fn a_reply_whose_length_does_not_match_is_none() {
        let reply = concat!(
            "HTTP/1.0 200 OK\r\n",
            "Content-Length: 99\r\n",
            "Connection: close\r\n",
            "\r\n",
            "{\"ok\":true}"
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (port, server) = serve_once(listener, reply.as_bytes()).await;
        let worker = http_worker(format!("http://127.0.0.1:{port}/")).unwrap();
        assert!(worker("/health".to_owned(), None).await.is_none());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn a_reply_without_a_length_is_none() {
        let reply = concat!(
            "HTTP/1.0 200 OK\r\n",
            "Connection: close\r\n",
            "\r\n",
            "{\"ok\":true}"
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (port, server) = serve_once(listener, reply.as_bytes()).await;
        let worker = http_worker(format!("http://127.0.0.1:{port}/")).unwrap();
        assert!(worker("/health".to_owned(), None).await.is_none());
        server.await.unwrap();
    }

    #[test]
    fn only_a_plain_http_origin_is_accepted() {
        assert!(http_worker("https://127.0.0.1:443/".to_owned()).is_none());
        assert!(http_worker("http://127.0.0.1:80/health".to_owned()).is_none());
        assert!(http_worker("http://127.0.0.1:80/?debug".to_owned()).is_none());
    }
}
