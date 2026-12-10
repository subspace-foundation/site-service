//! `/api/me/armory`: the things a signed-in account keeps on the site for itself (game modes, in
//! this version). The rules of what a kept item may be are in [`site_accounts::armory`]; this is
//! only the HTTP side. Nothing here is public: every route needs a session, and an item that is
//! not the caller's answers 404, the same as one that does not exist.

use axum::Json;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use site_accounts::armory::{
    ITEM_NAME_MAX, ItemWithBody, Kind, MODE_FORMAT, MODE_MAX_BYTES, MODES_PER_ACCOUNT,
};

use crate::ratelimit::Scope;
use crate::{ApiError, ApiResult, AppState, run, session_account, take_all};

/// Whether `id` could be an item id (16 base64url characters), so nothing else reaches the
/// database.
fn is_item_id(id: &str) -> bool {
    id.len() == 16
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn body_bytes(body: Result<Json<Value>, JsonRejection>) -> ApiResult<Vec<u8>> {
    let Json(v) = body.map_err(|e| {
        if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
            ApiError::new(
                StatusCode::PAYLOAD_TOO_LARGE,
                "too_large",
                format!("A game mode is at most {} KiB.", MODE_MAX_BYTES / 1024),
            )
        } else {
            ApiError::bad_request(e)
        }
    })?;
    serde_json::to_vec(&v).map_err(|_| ApiError::internal())
}

/// The account a write is for, after its bucket is taken.
async fn writer(st: &AppState, headers: &HeaderMap) -> ApiResult<i64> {
    let acct = session_account(st, headers).await?;
    take_all(st, &[(Scope::Armory, &acct.id.to_string())])?;
    Ok(acct.id)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListQuery {
    kind: Option<String>,
}

/// `GET /api/me/armory[?kind=mode]`: the account's items, last changed first, and the limits.
pub(crate) async fn list(
    State(st): State<AppState>,
    headers: HeaderMap,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> ApiResult<Json<Value>> {
    let Query(q) =
        query.map_err(|_| ApiError::bad_request_text("The only filter is ?kind=mode."))?;
    let kind = match q.kind.as_deref() {
        None | Some("") => None,
        Some(k) => Some(
            Kind::parse(k)
                .ok_or_else(|| ApiError::bad_request_text("The only kind kept so far is mode."))?,
        ),
    };
    let acct = session_account(&st, &headers).await?;
    let id = acct.id;
    let items = run(&st, move |a| a.armory(id, kind)).await?;
    Ok(Json(json!({
        "items": items,
        "limits": {
            "modes": MODES_PER_ACCOUNT,
            "mode_bytes": MODE_MAX_BYTES,
            "name_chars": ITEM_NAME_MAX,
            "format": MODE_FORMAT,
        },
    })))
}

/// `POST /api/me/armory`: keeps a new game mode (`foundation.mode/1`). `201` with the item.
pub(crate) async fn save(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> ApiResult<Response> {
    let bytes = body_bytes(body)?;
    let id = writer(&st, &headers).await?;
    let item: ItemWithBody = run(&st, move |a| a.save_mode(id, &bytes)).await?;
    Ok((StatusCode::CREATED, Json(item)).into_response())
}

/// `GET /api/me/armory/{id}`: one item, with what it holds.
pub(crate) async fn read(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(item): Path<String>,
) -> ApiResult<Json<ItemWithBody>> {
    let acct = session_account(&st, &headers).await?;
    if !is_item_id(&item) {
        return Err(site_accounts::Error::NoSuchItem.into());
    }
    let id = acct.id;
    Ok(Json(run(&st, move |a| a.armory_item(id, &item)).await?))
}

/// `PUT /api/me/armory/{id}`: replaces a game mode with new JSON (renaming is replacing with a
/// new `name`).
pub(crate) async fn replace(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(item): Path<String>,
    body: Result<Json<Value>, JsonRejection>,
) -> ApiResult<Json<ItemWithBody>> {
    let bytes = body_bytes(body)?;
    let id = writer(&st, &headers).await?;
    if !is_item_id(&item) {
        return Err(site_accounts::Error::NoSuchItem.into());
    }
    Ok(Json(
        run(&st, move |a| a.replace_mode(id, &item, &bytes)).await?,
    ))
}

/// `DELETE /api/me/armory/{id}`: removes an item.
pub(crate) async fn remove(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(item): Path<String>,
) -> ApiResult<StatusCode> {
    let id = writer(&st, &headers).await?;
    if !is_item_id(&item) {
        return Err(site_accounts::Error::NoSuchItem.into());
    }
    run(&st, move |a| a.remove_armory_item(id, &item)).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_item_shaped_ids_reach_the_database() {
        assert!(is_item_id("AbCd-_0123456789"));
        for id in [
            "",
            "short",
            "AbCd-_01234567890",
            "AbCd-_012345678/",
            "../../etc/passwd",
        ] {
            assert!(!is_item_id(id), "{id}");
        }
    }
}
