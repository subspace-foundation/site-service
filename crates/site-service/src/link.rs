//! The zone link's HTTP side: the WebSocket zones dial in on (`/link/v1`), and the account API
//! for codes, zones and relayed requests (`/api/me/link-codes`, `/api/me/zones`, ...).

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use site_link::{CodeKind, Link, LinkError, NewCode, Out, ZoneView, proto};

use crate::ratelimit::Scope;
use crate::{ApiError, ApiResult, AppState, ClientIp, session_account, take_all};

/// Send a ping this often; close a connection silent for [`IDLE`] (the spec's 30 and 90 s).
const PING: Duration = Duration::from_secs(30);
const IDLE: Duration = Duration::from_secs(90);

fn link(st: &AppState) -> ApiResult<Arc<Link>> {
    st.link().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "link_off",
            "Zone links are not available on this site.",
        )
    })
}

impl From<LinkError> for ApiError {
    fn from(e: LinkError) -> Self {
        let (status, code, message): (StatusCode, &str, String) = match e {
            LinkError::Internal => return ApiError::internal(),
            LinkError::NotFound => (
                StatusCode::NOT_FOUND,
                "not_found",
                "You have no such zone or binding.".into(),
            ),
            LinkError::NoBinding => (
                StatusCode::CONFLICT,
                "no_binding",
                "You have no player bound in this zone. Get a bind code here and type \
                 ?link <code> in the zone while logged in."
                    .into(),
            ),
            LinkError::Offline => (
                StatusCode::SERVICE_UNAVAILABLE,
                "zone_offline",
                "The zone is not connected to the site right now.".into(),
            ),
            LinkError::Busy => (
                StatusCode::TOO_MANY_REQUESTS,
                "zone_busy",
                "The zone is busy with other requests. Try again shortly.".into(),
            ),
            LinkError::Timeout => (
                StatusCode::GATEWAY_TIMEOUT,
                "zone_timeout",
                "The zone did not answer in time.".into(),
            ),
            LinkError::UnknownOp => (
                StatusCode::BAD_REQUEST,
                "unknown_op",
                "The site does not relay that operation.".into(),
            ),
            LinkError::Zone(z) => {
                let status = match z.code.as_str() {
                    "forbidden" | "scope_denied" => StatusCode::FORBIDDEN,
                    "not_found" => StatusCode::NOT_FOUND,
                    "bad_request" | "unknown_op" => StatusCode::BAD_REQUEST,
                    "unknown_binding" => StatusCode::CONFLICT,
                    "busy" => StatusCode::TOO_MANY_REQUESTS,
                    "too_large" => StatusCode::PAYLOAD_TOO_LARGE,
                    _ => StatusCode::BAD_GATEWAY,
                };
                // The zone's own words, kept short; `zone_error` marks where they came from.
                let message: String = z.message.chars().take(300).collect();
                let mut e = ApiError::new(status, "zone_error", message);
                e.zone_code = Some(z.code);
                return e;
            }
        };
        ApiError::new(status, code, message)
    }
}

// --- the WebSocket ----------------------------------------------------------------------------

/// `GET /link/v1`: a zone dials in.
pub(crate) async fn zone_socket(
    State(st): State<AppState>,
    ip: ClientIp,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> ApiResult<Response> {
    let link = link(&st)?;
    take_all(&st, &[(Scope::LinkIp, &ip.key())])?;
    let offered = headers
        .get_all(header::SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|p| p.trim() == proto::SUBPROTOCOL);
    if !offered {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "bad_subprotocol",
            format!(
                "A zone link offers the WebSocket subprotocol {}.",
                proto::SUBPROTOCOL
            ),
        ));
    }
    Ok(ws
        .protocols([proto::SUBPROTOCOL])
        .max_message_size(proto::MAX_FRAME)
        .max_frame_size(proto::MAX_FRAME)
        .on_upgrade(move |socket| pump(link, socket)))
}

/// Carries out one thing a session queued; false when the connection is to end.
async fn deliver(socket: &mut WebSocket, o: Out) -> bool {
    match o {
        Out::Text(t) => socket.send(Message::Text(t.into())).await.is_ok(),
        Out::Pause(d) => {
            tokio::time::sleep(d).await;
            true
        }
        Out::Close => false,
    }
}

/// Moves frames between one zone's socket and its session until either side closes, or until
/// [`site_link::PRE_AUTH`] passes with the zone not yet ready.
async fn pump(link: Arc<Link>, mut socket: WebSocket) {
    let Some((session, mut out)) = link.session() else {
        let _ = socket.send(Message::Close(None)).await;
        return;
    };
    let mut session = Some(session);
    let mut ping = tokio::time::interval(PING);
    let mut heard = Instant::now();
    let pre_auth = tokio::time::sleep(site_link::PRE_AUTH);
    tokio::pin!(pre_auth);
    loop {
        tokio::select! {
            () = &mut pre_auth, if session.as_ref().is_some_and(|s| s.zone_id().is_none()) => {
                tracing::debug!(target: "link", "a zone connection was not ready in time; closing");
                break;
            }
            m = socket.recv() => match m {
                Some(Ok(Message::Text(t))) => {
                    heard = Instant::now();
                    // The session's work is SQLite, so it runs off the async threads. What it
                    // queued (its answer, any Pause before it, a Close) is sent before the next
                    // frame is read, so a zone that sends several binds at once still waits out
                    // each failed one's pause.
                    let Some(mut s) = session.take() else { break };
                    match tokio::task::spawn_blocking(move || {
                        s.on_text(t.as_str());
                        s
                    })
                    .await
                    {
                        Ok(s) => session = Some(s),
                        Err(e) => {
                            tracing::error!(target: "link", "a zone frame's handling panicked: {e}");
                            break;
                        }
                    }
                    let mut open = true;
                    while let Ok(o) = out.try_recv() {
                        if !deliver(&mut socket, o).await {
                            open = false;
                            break;
                        }
                    }
                    if !open {
                        break;
                    }
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => heard = Instant::now(),
                // A binary frame is a protocol error; a close or an error ends the connection.
                _ => break,
            },
            o = out.recv() => match o {
                Some(o) => {
                    if !deliver(&mut socket, o).await {
                        break;
                    }
                }
                None => break,
            },
            _ = ping.tick() => {
                if heard.elapsed() > IDLE
                    || socket.send(Message::Ping(Default::default())).await.is_err()
                {
                    break;
                }
            }
        }
    }
    let _ = socket.send(Message::Close(None)).await;
}

// --- the account API --------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CodeBody {
    kind: CodeKind,
}

/// `POST /api/me/link-codes {kind}`: a claim or bind code.
pub(crate) async fn new_code(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Result<Json<CodeBody>, JsonRejection>,
) -> ApiResult<Json<NewCode>> {
    let Json(b) = body.map_err(ApiError::bad_request)?;
    let link = link(&st)?;
    let acct = session_account(&st, &headers).await?;
    take_all(&st, &[(Scope::Account, &acct.id.to_string())])?;
    Ok(Json(
        blocking(move || link.new_code(acct.id, b.kind)).await?,
    ))
}

/// `GET /api/me/zones`.
pub(crate) async fn zones(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let link = link(&st)?;
    let acct = session_account(&st, &headers).await?;
    let zones: Vec<ZoneView> = blocking(move || link.zones(acct.id)).await?;
    Ok(Json(json!({ "zones": zones })))
}

/// `DELETE /api/me/zones/{zone_id}`: the owner revokes a zone.
pub(crate) async fn revoke(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(zone_id): Path<String>,
) -> ApiResult<StatusCode> {
    let link = link(&st)?;
    let acct = session_account(&st, &headers).await?;
    take_all(&st, &[(Scope::Account, &acct.id.to_string())])?;
    blocking(move || link.revoke(acct.id, &zone_id)).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /api/me/bindings/{binding}`.
pub(crate) async fn unbind(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(binding): Path<String>,
) -> ApiResult<StatusCode> {
    let link = link(&st)?;
    let acct = session_account(&st, &headers).await?;
    take_all(&st, &[(Scope::Account, &acct.id.to_string())])?;
    blocking(move || link.unbind(acct.id, &binding)).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OpBody {
    op: String,
    #[serde(default)]
    args: Map<String, Value>,
    #[serde(default)]
    binding: Option<String>,
}

/// `POST /api/me/zones/{zone_id}/ops {op, args?, binding?}`: a read-only request relayed to the
/// zone as one of the account's bindings there. Answers `{"ok": <result>}`.
pub(crate) async fn op(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(zone_id): Path<String>,
    body: Result<Json<OpBody>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    let Json(b) = body.map_err(ApiError::bad_request)?;
    let link = link(&st)?;
    let acct = session_account(&st, &headers).await?;
    take_all(&st, &[(Scope::ZoneRequests, &acct.id.to_string())])?;
    let ok = link
        .request(acct.id, &zone_id, b.binding.as_deref(), &b.op, b.args)
        .await?;
    Ok(Json(json!({ "ok": ok })))
}

/// Runs a link call (SQLite) on a blocking thread.
async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, LinkError> + Send + 'static,
) -> ApiResult<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| {
            tracing::error!(target: "api", "a link call panicked: {e}");
            ApiError::internal()
        })?
        .map_err(ApiError::from)
}
