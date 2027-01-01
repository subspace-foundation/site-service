//! The zone link's HTTP side: the WebSocket zones dial in on (`/link/v1`), and the account API
//! for codes, zones and relayed requests (`/api/me/link-codes`, `/api/me/zones`, ...).

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Json;
use axum::body::Body;
use axum::extract::rejection::JsonRejection;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use site_link::{CodeKind, Link, LinkError, NewCode, Out, ZoneView, proto};

use crate::features::{self, Catalogue, ZoneFacts};
use crate::ratelimit::Scope;
use crate::{
    ApiError, ApiResult, AppState, ClientIp, run, session_account, session_token, take_all,
};

/// Send a ping this often; close a connection silent for [`IDLE`] (the spec's 30 and 90 s).
const PING: Duration = Duration::from_secs(30);
const IDLE: Duration = Duration::from_secs(90);

/// Reads the ops route's JSON body: at most [`crate::OPS_BODY_LIMIT`] bytes, within
/// [`crate::OPS_BODY_TIMEOUT`]. A body that is not JSON, not `application/json`, too long or too
/// slow is the site's `bad_request` (`request_timeout` for too slow).
async fn read_op_body(headers: &HeaderMap, body: Body, wait: Duration) -> ApiResult<OpBody> {
    let json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|t| {
            let t = t.trim();
            t.eq_ignore_ascii_case("application/json")
                || (t.len() > 5 && t[t.len() - 5..].eq_ignore_ascii_case("+json"))
        });
    if !json {
        return Err(ApiError::bad_request_text(
            "The request could not be read: Expected request with `Content-Type: application/json`",
        ));
    }
    let bytes = tokio::time::timeout(wait, axum::body::to_bytes(body, crate::OPS_BODY_LIMIT))
        .await
        .map_err(|_| {
            ApiError::new(
                StatusCode::REQUEST_TIMEOUT,
                "request_timeout",
                "The request's body did not arrive in time.".to_owned(),
            )
        })?
        .map_err(|_| {
            ApiError::bad_request_text("The request could not be read: length limit exceeded")
        })?;
    serde_json::from_slice(&bytes).map_err(|e| {
        ApiError::new(
            StatusCode::BAD_REQUEST,
            "bad_request",
            format!("The request could not be read: {e}"),
        )
    })
}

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
            LinkError::BadAnswer => (
                StatusCode::BAD_GATEWAY,
                "zone_bad_answer",
                "The zone's answer could not be read.".into(),
            ),
            LinkError::Zone(z) => {
                let status = match z.code.as_str() {
                    "forbidden" | "scope_denied" => StatusCode::FORBIDDEN,
                    "not_found" => StatusCode::NOT_FOUND,
                    "bad_request" | "unknown_op" => StatusCode::BAD_REQUEST,
                    "unknown_binding" => StatusCode::CONFLICT,
                    "busy" => StatusCode::TOO_MANY_REQUESTS,
                    "too_large" => StatusCode::PAYLOAD_TOO_LARGE,
                    "not_installed" | "already_installed" | "not_newer" | "not_placed"
                    | "in_use" | "blocked" => StatusCode::CONFLICT,
                    // The arena ops' refusals (zone-link 0.3.0): the zone's records or policy.
                    "name_refused" | "name_taken" | "limit_reached" | "wrong_state"
                    | "unknown_player" | "occupied" => StatusCode::CONFLICT,
                    "source_denied" | "hash_mismatch" | "signature_rejected" | "invalid_bundle"
                    | "bundle_mismatch" | "unmet" | "bad_settings" => {
                        StatusCode::UNPROCESSABLE_ENTITY
                    }
                    // The owner writes' refusals (zone-link 0.4.0): what was sent, or the arena.
                    "bad_value" | "invalid_file" | "invalid_pack" | "has_scripts"
                    | "not_cosmetic" => StatusCode::UNPROCESSABLE_ENTITY,
                    "pack_conflict" => StatusCode::CONFLICT,
                    "no_such_file" => StatusCode::NOT_FOUND,
                    // The bot ops' refusals (zone-link 0.6.0): the arena or the zone as it is now,
                    // or what was sent.
                    "not_running" | "bots_off" => StatusCode::CONFLICT,
                    "bad_team" | "no_such_region" => StatusCode::UNPROCESSABLE_ENTITY,
                    "no_such_bot" => StatusCode::NOT_FOUND,
                    // The co-moderator ops' refusal (zone-link 0.10.0): the player named is not
                    // one of the arena's co-moderators.
                    "not_comod" => StatusCode::NOT_FOUND,
                    // The owner feature ops' refusals (zone-link 0.5.0): a bundle the zone does
                    // not let owners use, or another version than the one installed.
                    "not_for_owners" => StatusCode::UNPROCESSABLE_ENTITY,
                    "wrong_version" => StatusCode::CONFLICT,
                    // The control ops' refusals (zone-link 0.16.0): a restart time out of range,
                    // or no restart to cancel.
                    "bad_time" => StatusCode::UNPROCESSABLE_ENTITY,
                    "no_restart" => StatusCode::CONFLICT,
                    // The owner script ops' refusals (zone-link 0.27.0): a source that does not
                    // compile, or a script the arena does not have.
                    "compile_failed" => StatusCode::UNPROCESSABLE_ENTITY,
                    "no_such_script" => StatusCode::NOT_FOUND,
                    // The owner timer ops' refusal (zone-link 0.32.0): a timer that breaks the
                    // rules.
                    "bad_timer" => StatusCode::UNPROCESSABLE_ENTITY,
                    // The owner look op's refusal (zone-link 0.41.0): a pack that is not one of
                    // the zone's own.
                    "no_such_pack" => StatusCode::NOT_FOUND,
                    _ => StatusCode::BAD_GATEWAY,
                };
                // The zone's own words, kept short; `zone_error` marks where they came from.
                let message: String = z.message.chars().take(300).collect();
                let mut e = ApiError::new(status, "zone_error", message);
                e.zone_code = Some(z.code);
                e.zone_detail = Some(bounded_detail(z.detail));
                return e;
            }
        };
        ApiError::new(status, code, message)
    }
}

/// The members of a feature op's error the site passes on (spec "Errors of the feature ops").
const DETAIL_MEMBERS: &[&str] = &[
    "stage",
    "rolled_back",
    "arena",
    "check",
    "unmet",
    "settings",
    "by",
    // `limit_reached` says which limit: "per_player", "per_day", "per_minute" or "files", and
    // since zone-link 0.5.0 "features" or "arenas", since 0.6.0 "bots", "bots_per_player" or
    // "matches", since 0.10.0 "comods", and since 0.16.0 "invites", "messages", "message_secs"
    // or "restarts".
    "limit",
    // A `set_bots` refusal says which of its changes, from 0 (zone-link 0.6.0); since 0.16.0
    // `unknown_player` says which name of `invited`, and `limit_reached` "message_secs" which
    // timed message.
    "index",
    // `bad_value` says which setting.
    "section",
    "key",
    // `compile_failed` gives the compiler's first error, `[{"line", "message"}]` (zone-link
    // 0.27.0).
    "errors",
    // `bad_timer` says which member of the timer at `index` (zone-link 0.32.0).
    "field",
];
/// The most of a zone's error detail the site passes on, serialized.
pub(crate) const DETAIL_MAX: usize = 4096;

/// A value from a zone cut to size: text to 300 characters, lists to 64 items, objects to 16
/// members, three levels deep.
fn clamp(v: Value, depth: u8) -> Value {
    match v {
        Value::String(s) if s.chars().count() > 300 => Value::String(s.chars().take(300).collect()),
        Value::Array(a) if depth > 0 => Value::Array(
            a.into_iter()
                .take(64)
                .map(|x| clamp(x, depth - 1))
                .collect(),
        ),
        Value::Object(o) if depth > 0 => Value::Object(
            o.into_iter()
                .take(16)
                .map(|(k, x)| (k.chars().take(64).collect(), clamp(x, depth - 1)))
                .collect(),
        ),
        Value::Array(_) | Value::Object(_) => Value::Null,
        v => v,
    }
}

/// The spec's members of a zone's error, each cut to size, and nothing else. Over
/// [`DETAIL_MAX`] in all, they are dropped and `omitted` says so.
fn bounded_detail(detail: Map<String, Value>) -> Map<String, Value> {
    let kept: Map<String, Value> = detail
        .into_iter()
        .filter(|(k, _)| DETAIL_MEMBERS.contains(&k.as_str()))
        .map(|(k, v)| (k, clamp(v, 3)))
        .collect();
    if serde_json::to_string(&kept).map_or(usize::MAX, |s| s.len()) > DETAIL_MAX {
        let mut m = Map::new();
        m.insert("omitted".into(), json!(true));
        return m;
    }
    kept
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

/// The ops whose bundle the site fills in from the catalogue.
const FETCHING_OPS: &[&str] = &[
    "check_feature",
    "install_feature",
    "update_feature",
    "install_arena_feature",
];
/// The ops whose stages can be followed as server-sent events.
const STAGED_OPS: &[&str] = &["install_feature", "update_feature", "install_arena_feature"];

fn catalogue(st: &AppState) -> ApiResult<Arc<Catalogue>> {
    st.catalogue().ok_or_else(|| {
        ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "catalogue_off",
            "This site has no bundle catalogue.",
        )
    })
}

/// Fills in a fetching op's `url`, `sha256` and `signature` from the official list, by `id`
/// and `version`. A request that names them itself is refused: the site relays only the
/// bundles on its list.
fn fill_bundle(cat: &Catalogue, args: &mut Map<String, Value>) -> ApiResult<()> {
    if ["url", "sha256", "signature"]
        .iter()
        .any(|k| args.contains_key(*k))
    {
        return Err(ApiError::bad_request_text(
            "Name a bundle by id and version; the site fills in where it comes from.",
        ));
    }
    let (Some(id), Some(version)) = (
        args.get("id").and_then(Value::as_str),
        args.get("version").and_then(Value::as_str),
    ) else {
        return Err(ApiError::bad_request_text(
            "A bundle is named by id and version.",
        ));
    };
    let e = cat.find(id, version).ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            "not_official",
            "That bundle and version are not in the Foundation's catalogue.",
        )
    })?;
    args.insert("url".into(), json!(e.url));
    args.insert("sha256".into(), json!(e.sha256));
    args.insert("signature".into(), json!(e.signature));
    Ok(())
}

fn wants_events(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(',')
                .any(|t| t.trim().starts_with("text/event-stream"))
        })
}

/// `POST /api/me/zones/{zone_id}/ops {op, args?, binding?}`: a request relayed to the zone as
/// one of the account's bindings there. Answers `{"ok": <result>}`; with `Accept:
/// text/event-stream`, `install_feature`, `update_feature` and `install_arena_feature` answer with their stages as
/// server-sent events instead (`docs/api.md`).
pub(crate) async fn op(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(zone_id): Path<String>,
    body: Body,
) -> ApiResult<Response> {
    let link = link(&st)?;
    let acct = session_account(&st, &headers).await?;
    let mut b = read_op_body(&headers, body, crate::OPS_BODY_TIMEOUT).await?;
    let fetching = FETCHING_OPS.contains(&b.op.as_str());
    let changes = site_link::changes_features(&b.op, &b.args);
    let arena_change = site_link::changes_arenas(&b.op, &b.args);
    if fetching || changes || arena_change {
        // A change of features comes only from the site's own pages: the general check lets a
        // request without an Origin through, this one does not.
        if headers.get(header::ORIGIN).is_none() {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "bad_origin",
                "This request did not say which site it came from.",
            ));
        }
    }
    if fetching {
        let cat = catalogue(&st)?;
        fill_bundle(&cat, &mut b.args)?;
    }
    let acct_key = acct.id.to_string();
    let zone_key = format!("{}:{zone_id}", acct.id);
    // a dry run (zone-link 0.14.0, 0.30.0, 0.41.0) counts as the read it is
    let owner_write = site_link::owner_writes(&b.op, &b.args);
    if (fetching || changes) && !owner_write {
        take_all(
            &st,
            &[
                (Scope::ZoneRequests, &acct_key),
                (Scope::FeatureOps, &zone_key),
            ],
        )?;
    } else if b.op == "request_arena" {
        take_all(
            &st,
            &[
                (Scope::ZoneRequests, &acct_key),
                (Scope::ArenaRequests, &acct_key),
            ],
        )?;
    } else if owner_write {
        take_all(
            &st,
            &[
                (Scope::ZoneRequests, &acct_key),
                (Scope::OwnerWrites, &zone_key),
            ],
        )?;
    } else if arena_change {
        take_all(
            &st,
            &[
                (Scope::ZoneRequests, &acct_key),
                (Scope::ArenaOps, &zone_key),
            ],
        )?;
    } else {
        take_all(&st, &[(Scope::ZoneRequests, &acct_key)])?;
    }
    let arena_op = site_link::ARENA_OPS.contains(&b.op.as_str());
    let events = STAGED_OPS.contains(&b.op.as_str()) && wants_events(&headers);
    let call = link.send(acct.id, &zone_id, b.binding.as_deref(), &b.op, b.args)?;
    if !events {
        let answer = link.answer(call).await;
        if b.op == "request_arena"
            && let Err(LinkError::Zone(z)) = &answer
            && matches!(z.code.as_str(), "name_taken" | "name_refused")
        {
            // A name the zone will not take costs nothing of the zone's policy, so it does not
            // count against the account's requests for the day.
            st.0.limits.give_back(Scope::ArenaRequests, &acct_key);
        }
        let ok = answer.map_err(ApiError::from)?;
        if matches!(b.op.as_str(), "zone_info" | "list_arenas") {
            // What the zone said of itself, for the public arena directory, which never asks a
            // zone anything itself.
            let (l, z, op, o) = (link.clone(), zone_id.clone(), b.op.clone(), ok.clone());
            blocking(move || {
                l.note_zone_answer(&z, &op, &o);
                Ok(())
            })
            .await?;
        }
        if arena_op && !link.sends_records(&zone_id) {
            // Events from a zone before 0.3.1 do not carry an arena's pitch; the records in the
            // answer do.
            let (l, z, o) = (link.clone(), zone_id.clone(), ok.clone());
            blocking(move || {
                l.note_arena_records(&z, &o);
                Ok(())
            })
            .await?;
        }
        return Ok(Json(json!({ "ok": ok })).into_response());
    }
    // The zone has the request; its stages and answer go to the page as they come. The op goes
    // on if the page goes away: the zone decides, and the result is in list_features.
    // At most one event per stage and the last, so the channel never fills; a page that reads
    // slowly loses nothing.
    let (tx, rx) = tokio::sync::mpsc::channel::<Event>(proto::STAGES.len() + 1);
    tokio::spawn(async move {
        let progress = tx.clone();
        let res = link
            .answer_with_progress(call, move |stage| {
                let _ = progress.try_send(
                    Event::default()
                        .event("progress")
                        .data(json!({ "stage": stage }).to_string()),
                );
            })
            .await;
        let last = match res {
            Ok(ok) => Event::default()
                .event("done")
                .data(json!({ "ok": ok }).to_string()),
            Err(e) => Event::default()
                .event("failed")
                .data(json!({ "error": ApiError::from(e).body() }).to_string()),
        };
        let _ = tx.send(last).await;
        // `tx` drops here, and the stream ends after the last event.
    });
    let stream = futures_util::stream::unfold(rx, |mut rx| async move {
        rx.recv()
            .await
            .map(|e| (Ok::<Event, std::convert::Infallible>(e), rx))
    });
    Ok(Sse::new(stream).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CatalogueQuery {
    #[serde(default)]
    binding: Option<String>,
}

/// What `zone_info` reports the zone can run with (`server_api`, `capabilities`, `modules`, spec
/// 0.2.1), with its installed features from `list_features`; `None` when it does not report them,
/// or sends them partly or malformed.
fn zone_facts(info: &Map<String, Value>, installed: &[Value]) -> Option<ZoneFacts> {
    let f = proto::zone_facts(info).ok().flatten()?;
    let features = installed
        .iter()
        .filter_map(|f| {
            Some((
                f.get("id")?.as_str()?.to_owned(),
                f.get("version")?.as_str()?.to_owned(),
            ))
        })
        .collect();
    Some(ZoneFacts {
        server_api: f.server_api,
        capabilities: f.capabilities,
        features,
        modules: f.modules,
    })
}

/// `GET /api/me/zones/{zone_id}/rights[?binding=]` (zone-link 0.28.0 `my_rights`): what the
/// account's player may do in the zone, asked of the zone at this request and kept nowhere.
/// Answers `{"ok": <rights>}`, or `{"ok": null}` when the zone does not offer `my_rights`
/// (`docs/api.md`).
pub(crate) async fn rights(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(zone_id): Path<String>,
    query: Result<axum::extract::Query<CatalogueQuery>, axum::extract::rejection::QueryRejection>,
) -> ApiResult<Json<Value>> {
    let axum::extract::Query(q) = query.map_err(|e| ApiError::bad_request_text(&e.body_text()))?;
    let link = link(&st)?;
    let acct = session_account(&st, &headers).await?;
    take_all(&st, &[(Scope::ZoneRequests, &acct.id.to_string())])?;
    let rights = link
        .my_rights(acct.id, &zone_id, q.binding.as_deref())
        .await?;
    Ok(Json(json!({ "ok": rights })))
}

/// `GET /api/me/zones/{zone_id}/catalogue[?binding=]`: the Foundation's feature catalogue, each
/// entry marked with whether it can run in this zone and why not (`docs/api.md`).
pub(crate) async fn catalogue_for_zone(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(zone_id): Path<String>,
    query: Result<axum::extract::Query<CatalogueQuery>, axum::extract::rejection::QueryRejection>,
) -> ApiResult<Json<Value>> {
    let axum::extract::Query(q) = query.map_err(|e| ApiError::bad_request_text(&e.body_text()))?;
    let link = link(&st)?;
    let cat = catalogue(&st)?;
    let acct = session_account(&st, &headers).await?;
    take_all(&st, &[(Scope::ZoneRequests, &acct.id.to_string())])?;
    let binding = q.binding.as_deref();
    let info = link
        .request(acct.id, &zone_id, binding, "zone_info", Map::new())
        .await?;
    let has_features = info
        .get("scopes")
        .and_then(Value::as_array)
        .is_some_and(|s| s.iter().any(|x| x == "features"));
    // A binding may read zone_info and still not see the zone's features (no feature rights
    // there): the catalogue is then given with what is installed unknown. An arena's owner is
    // refused with `owner_route_removed` when the zone lets owners add only the features it lists
    // (zone-link 0.5.0); they add one with the owner feature ops, from this same catalogue.
    let (installed, blocked, known) = if has_features {
        match link
            .request(acct.id, &zone_id, binding, "list_features", Map::new())
            .await
        {
            Ok(l) => (
                l.get("features")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
                l.get("blocked").and_then(Value::as_bool),
                true,
            ),
            Err(LinkError::Zone(z))
                if matches!(
                    z.code.as_str(),
                    "forbidden" | "scope_denied" | "owner_route_removed"
                ) =>
            {
                (Vec::new(), None, false)
            }
            Err(e) => return Err(e.into()),
        }
    } else {
        (Vec::new(), Some(false), true)
    };
    let facts = if known {
        zone_facts(&info, &installed)
    } else {
        None
    };
    let entries = cat.entries();
    let list: Vec<Value> = entries
        .iter()
        .map(|e| {
            let mut v = Value::Object(e.raw.clone());
            let have = installed
                .iter()
                .find(|f| f.get("id").and_then(Value::as_str) == Some(e.id.as_str()))
                .and_then(|f| f.get("version").cloned());
            v["installed"] = have.unwrap_or(Value::Null);
            let (runnable, why): (Value, Value) = if !known {
                (
                    Value::Null,
                    json!("Your player in this zone cannot see which bundles it has."),
                )
            } else if !has_features {
                (
                    json!(false),
                    json!("The zone does not take bundle operations from the site."),
                )
            } else if let Some(z) = &facts {
                // Where it may run: anywhere it allows, so a zone-wide bundle in one arena is not
                // held against it.
                let mut unmet: Vec<Value> = Vec::new();
                for scope in ["zone", "arena"] {
                    let u = features::resolve(e, z, scope);
                    if u.is_empty() {
                        unmet.clear();
                        break;
                    }
                    if unmet.is_empty() || u.len() < unmet.len() {
                        unmet = u;
                    }
                }
                v["unmet"] = json!(unmet);
                if unmet.is_empty() {
                    (json!(true), Value::Null)
                } else {
                    (
                        json!(false),
                        json!("The zone lacks what this bundle needs."),
                    )
                }
            } else {
                (
                    Value::Null,
                    json!("The zone does not report what it can run."),
                )
            };
            v["runnable"] = runnable;
            v["reason"] = why;
            v
        })
        .collect();
    Ok(Json(
        json!({ "features": list, "blocked": blocked, "installed_known": known }),
    ))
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

// ---- public arena pages (zone-link 0.3.0) ------------------------------------------------------

fn no_such_zone() -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        "not_found",
        "There is no linked zone with that id.",
    )
}

/// `GET /api/zones/{zone_id}/arenas`: a linked zone's active owned arenas, from the events it
/// sent. Public: names, owners, pitches and when each was made, nothing about accounts.
pub(crate) async fn public_arenas(
    State(st): State<AppState>,
    ip: ClientIp,
    Path(zone_id): Path<String>,
) -> ApiResult<Json<Value>> {
    take_all(&st, &[(Scope::PublicArenas, &ip.key())])?;
    let link = link(&st)?;
    if !proto::is_identifier(&zone_id) {
        return Err(no_such_zone());
    }
    let list = blocking(move || link.public_arenas(&zone_id))
        .await?
        .ok_or_else(no_such_zone)?;
    Ok(Json(json!({ "arenas": list })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ArenaLogQuery {
    #[serde(default)]
    after: Option<u64>,
    #[serde(default)]
    arena: Option<String>,
}

/// `GET /api/zones/{zone_id}/arena-log[?after=&arena=]`: a linked zone's public arena log as the
/// site has it, oldest first, 200 at most. Each event has only what the zone's log has: names,
/// kinds, times and public reasons.
pub(crate) async fn public_arena_log(
    State(st): State<AppState>,
    ip: ClientIp,
    Path(zone_id): Path<String>,
    query: Result<axum::extract::Query<ArenaLogQuery>, axum::extract::rejection::QueryRejection>,
) -> ApiResult<Json<Value>> {
    take_all(&st, &[(Scope::PublicArenas, &ip.key())])?;
    let axum::extract::Query(q) = query.map_err(|e| ApiError::bad_request_text(&e.body_text()))?;
    let link = link(&st)?;
    if !proto::is_identifier(&zone_id) {
        return Err(no_such_zone());
    }
    let arena = match q.arena {
        Some(a) => {
            let a = a.to_ascii_lowercase();
            if !proto::is_requestable_name(&a) {
                return Err(ApiError::bad_request_text("That is not an arena name."));
            }
            Some(a)
        }
        None => None,
    };
    let after = q.after.unwrap_or(0);
    let events = blocking(move || link.public_arena_log(&zone_id, arena.as_deref(), after))
        .await?
        .ok_or_else(no_such_zone)?;
    Ok(Json(json!({ "events": events })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DirectoryQuery {
    #[serde(default)]
    zone: Option<String>,
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    after: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    owner: Option<String>,
}

/// How long a page of the arena directory may be kept by a browser or cache, in seconds.
pub const DIRECTORY_MAX_AGE: u32 = 60;

/// `GET /api/arenas[?zone=&q=&name=&owner=&after=&limit=]`: the public arena directory, the active
/// owned arenas of every linked zone, most recently changed first. `owner` keeps one Foundation
/// pilot's arenas (see [`site_link::DirectoryQuery::owner`]), for the pilot's profile. Public, and only what the zones'
/// logs and answers made public: never an account, an email or an upload. A signed-in viewer
/// also gets its own hidden and invite-only arenas, in an answer marked private. It never asks a
/// zone anything; zone names and player counts are what earlier relayed answers said.
pub(crate) async fn arena_directory(
    State(st): State<AppState>,
    ip: ClientIp,
    headers: HeaderMap,
    query: Result<axum::extract::Query<DirectoryQuery>, axum::extract::rejection::QueryRejection>,
) -> ApiResult<Response> {
    take_all(&st, &[(Scope::PublicArenas, &ip.key())])?;
    let axum::extract::Query(q) = query.map_err(|e| ApiError::bad_request_text(&e.body_text()))?;
    let link = link(&st)?;
    if q.zone.as_deref().is_some_and(|z| !proto::is_identifier(z)) {
        return Err(ApiError::bad_request_text("That is not a zone id."));
    }
    let search = match q.q.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(s) if s.chars().count() > site_link::SEARCH_MAX || s.chars().any(char::is_control) => {
            return Err(ApiError::bad_request_text(&format!(
                "A search is at most {} characters, on one line.",
                site_link::SEARCH_MAX
            )));
        }
        Some(s) => Some(s.to_owned()),
    };
    // One arena by its exact name: the same limits as a search, and not empty.
    let name = match q.name.as_deref().map(str::trim) {
        None => None,
        Some(s)
            if s.is_empty()
                || s.chars().count() > site_link::SEARCH_MAX
                || s.chars().any(char::is_control) =>
        {
            return Err(ApiError::bad_request_text(&format!(
                "An arena name is 1 to {} characters, on one line.",
                site_link::SEARCH_MAX
            )));
        }
        Some(s) => Some(s.to_owned()),
    };
    // A pilot name: the pilot name rules' length, on one line.
    let owner = match q.owner.as_deref().map(str::trim) {
        None => None,
        Some(s)
            if s.chars().count() < site_accounts::rules::NAME_MIN
                || s.chars().count() > site_accounts::rules::NAME_MAX
                || s.chars().any(char::is_control) =>
        {
            return Err(ApiError::bad_request_text(&format!(
                "An owner is a pilot name, {} to {} characters.",
                site_accounts::rules::NAME_MIN,
                site_accounts::rules::NAME_MAX
            )));
        }
        Some(s) => Some(s.to_owned()),
    };
    let after = match q.after.as_deref() {
        None => None,
        Some(a) => Some(site_link::DirectoryCursor::parse(a).ok_or_else(|| {
            ApiError::bad_request_text("That is not a page of the arena directory.")
        })?),
    };
    let limit = q.limit.unwrap_or(site_link::DIRECTORY_PAGE);
    if !(1..=site_link::DIRECTORY_PAGE_MAX).contains(&limit) {
        return Err(ApiError::bad_request_text(&format!(
            "The limit is from 1 to {}.",
            site_link::DIRECTORY_PAGE_MAX
        )));
    }
    // A signed-in viewer also sees its own hidden and invite-only arenas; that answer is its own.
    let viewer = match session_token(&st, &headers) {
        Some(t) => run(&st, move |a| a.account_for_session(&t))
            .await
            .ok()
            .map(|a| a.id),
        None => None,
    };
    let dq = site_link::DirectoryQuery {
        zone: q.zone,
        q: search,
        name,
        after,
        limit,
        viewer,
        owner,
    };
    let (arenas, next) = blocking(move || link.directory(&dq)).await?;
    let body = json!({ "arenas": arenas, "next": next }).to_string();
    let etag = {
        use sha2::{Digest, Sha256};
        let h = Sha256::digest(body.as_bytes());
        format!("\"{}\"", proto::hex(&h[..16]))
    };
    let cache = if viewer.is_some() {
        format!("private, max-age={DIRECTORY_MAX_AGE}")
    } else {
        format!("public, max-age={DIRECTORY_MAX_AGE}")
    };
    let fresh = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(',')
                .map(|t| t.trim().trim_start_matches("W/"))
                .any(|t| t == etag || t == "*")
        });
    let mut res = if fresh {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        ([(header::CONTENT_TYPE, "application/json")], body).into_response()
    };
    let h = res.headers_mut();
    if let (Ok(e), Ok(c)) = (etag.parse(), cache.parse()) {
        h.insert(header::ETAG, e);
        h.insert(header::CACHE_CONTROL, c);
    }
    // What a signed-in viewer gets depends on its session, so a cache keys on the cookie.
    h.insert(header::VARY, header::HeaderValue::from_static("Cookie"));
    Ok(res)
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::StreamExt;

    fn json_headers() -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static("application/json"),
        );
        h
    }

    #[tokio::test]
    async fn a_body_that_stalls_is_given_up_on_after_the_wait() {
        let chunk = axum::body::Bytes::from_static(b"{\"op\": \"zone_info\", ");
        let stream = futures_util::stream::once(async move { Ok::<_, std::io::Error>(chunk) })
            .chain(futures_util::stream::pending());
        let wait = Duration::from_millis(100);
        let started = Instant::now();
        let r = tokio::time::timeout(
            Duration::from_secs(5),
            read_op_body(&json_headers(), Body::from_stream(stream), wait),
        )
        .await
        .expect("given up on within the wait, not hung");
        let e = r.err().expect("given up on");
        assert_eq!(e.status, StatusCode::REQUEST_TIMEOUT);
        assert_eq!(e.code, "request_timeout");
        assert!(started.elapsed() >= wait);
    }

    #[tokio::test]
    async fn a_whole_body_is_read() {
        let body = Body::from(r#"{"op": "zone_info"}"#);
        let Ok(b) = read_op_body(&json_headers(), body, Duration::from_secs(5)).await else {
            panic!("read");
        };
        assert_eq!(b.op, "zone_info");
    }
}
