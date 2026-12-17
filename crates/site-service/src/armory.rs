//! `/api/me/armory`: the things a signed-in account keeps on the site for itself: game modes, and
//! files (maps, tilesets, graphics, banners, map objects and level files, checked by [`crate::sheets`]). The rules of what a kept item may be are in [`site_accounts::armory`]; this is
//! only the HTTP side. Nothing here is public: every route needs a session, and an item that is
//! not the caller's answers 404, the same as one that does not exist.

use axum::Json;
use axum::body::Body;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::header;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use site_accounts::armory::{
    FILE_BYTES_PER_ACCOUNT, FILES_PER_ACCOUNT, ITEM_NAME_MAX, Kind, MODE_FORMAT, MODE_MAX_BYTES,
    MODES_PER_ACCOUNT, NewFile,
};

use crate::ratelimit::Scope;
use crate::{ApiError, ApiResult, AppState, run, session_account, sheets, take_all};

/// Whether `id` could be an item id (16 base64url characters), so nothing else reaches the
/// database.
pub(crate) fn is_item_id(id: &str) -> bool {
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

/// Adds `url` beside every `file` in `v` (an item, a list of them, or anything holding them):
/// where the file is served.
pub(crate) fn with_urls(st: &AppState, mut v: Value) -> Value {
    fn walk(up: &crate::uploads::Uploads, v: &mut Value) {
        match v {
            Value::Object(o) => {
                if let Some(Value::String(f)) = o.get("file") {
                    let url = up.armory_url(f);
                    o.insert("url".into(), Value::String(url));
                }
                o.values_mut().for_each(|v| walk(up, v));
            }
            Value::Array(a) => a.iter_mut().for_each(|v| walk(up, v)),
            _ => {}
        }
    }
    if let Some(up) = st.0.uploads.as_deref() {
        walk(up, &mut v);
    }
    v
}

fn item_json(st: &AppState, item: impl serde::Serialize) -> ApiResult<Value> {
    Ok(with_urls(
        st,
        serde_json::to_value(item).map_err(|_| ApiError::internal())?,
    ))
}

/// The account a write is for, after its bucket is taken.
pub(crate) async fn writer(st: &AppState, headers: &HeaderMap) -> ApiResult<i64> {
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
    let Query(q) = query.map_err(|_| ApiError::bad_request_text("The only filter is ?kind=."))?;
    let kind = match q.kind.as_deref() {
        None | Some("") => None,
        Some(k) => Some(Kind::parse(k).ok_or_else(|| {
            ApiError::bad_request_text(
                "A kind is mode, map, tileset, graphic, banner, mapobject or lvz.",
            )
        })?),
    };
    let acct = session_account(&st, &headers).await?;
    let id = acct.id;
    let items = run(&st, move |a| a.armory(id, kind)).await?;
    Ok(Json(json!({
        "items": item_json(&st, items)?,
        "limits": {
            "modes": MODES_PER_ACCOUNT,
            "mode_bytes": MODE_MAX_BYTES,
            "name_chars": ITEM_NAME_MAX,
            "format": MODE_FORMAT,
            "files": FILES_PER_ACCOUNT,
            "file_bytes": FILE_BYTES_PER_ACCOUNT,
            "file_max": {
                "map": sheets::max(Kind::Map),
                "tileset": sheets::max(Kind::Tileset),
                "graphic": sheets::max(Kind::Graphic),
                "banner": sheets::max(Kind::Banner),
                "mapobject": sheets::max(Kind::MapObject),
                "lvz": sheets::max(Kind::Lvz),
            },
            "prompt_chars": site_accounts::armory::PROMPT_MAX,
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
    let item = run(&st, move |a| a.save_mode(id, &bytes)).await?;
    Ok((StatusCode::CREATED, Json(item_json(&st, item)?)).into_response())
}

/// `GET /api/me/armory/{id}`: one item, with what it holds.
pub(crate) async fn read(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(item): Path<String>,
) -> ApiResult<Json<Value>> {
    let acct = session_account(&st, &headers).await?;
    if !is_item_id(&item) {
        return Err(site_accounts::Error::NoSuchItem.into());
    }
    let id = acct.id;
    let item = run(&st, move |a| a.armory_item(id, &item)).await?;
    Ok(Json(item_json(&st, item)?))
}

/// `PUT /api/me/armory/{id}`: replaces a game mode with new JSON (renaming is replacing with a
/// new `name`).
pub(crate) async fn replace(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(item): Path<String>,
    body: Result<Json<Value>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    let bytes = body_bytes(body)?;
    let id = writer(&st, &headers).await?;
    if !is_item_id(&item) {
        return Err(site_accounts::Error::NoSuchItem.into());
    }
    let item = run(&st, move |a| a.replace_mode(id, &item, &bytes)).await?;
    Ok(Json(item_json(&st, item)?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FileQuery {
    kind: String,
    sheet: Option<String>,
    name: String,
    made_by: String,
    credit: Option<String>,
}

/// `POST /api/me/armory/files?kind=&sheet=&name=&made_by=[&credit=]`, the raw file as the body:
/// checks it is a file of `kind` and keeps it. `credit` is how it was made, as a JSON object
/// ([`site_accounts::armory::Credit`]). `201` with the item and its `url`.
pub(crate) async fn upload_file(
    State(st): State<AppState>,
    headers: HeaderMap,
    query: Result<Query<FileQuery>, QueryRejection>,
    body: Body,
) -> ApiResult<Response> {
    let up = crate::uploads::uploads(&st)?;
    let Query(q) = query.map_err(|_| {
        ApiError::bad_request_text(
            "A file upload says ?kind=map|tileset|graphic|banner|mapobject|lvz&name=&made_by= (and \
             &sheet= for a graphic whose size fits more than one stock sheet, and &credit= for how \
             it was made).",
        )
    })?;
    let kind = Kind::parse(&q.kind)
        .filter(|k| k.is_file())
        .ok_or_else(|| {
            ApiError::bad_request_text(
                "A file is a map, tileset, graphic, banner, mapobject or lvz.",
            )
        })?;
    // The credit is checked before the body is read, so a bad one costs no upload.
    let credit = q
        .credit
        .as_deref()
        .map(site_accounts::armory::check_credit)
        .transpose()?;
    let acct = session_account(&st, &headers).await?;
    // Only the site's own pages upload, as for owner uploads.
    if headers.get(header::ORIGIN).is_none() {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "bad_origin",
            "This request did not say which site it came from.",
        ));
    }
    let too_large = || {
        let max = sheets::max(kind);
        let size = if max >= 1024 * 1024 {
            format!("{} MiB", max / (1024 * 1024))
        } else {
            format!("{} KiB", max / 1024)
        };
        ApiError::new(
            StatusCode::PAYLOAD_TOO_LARGE,
            "too_large",
            format!("A {} may be at most {size}.", kind.name()),
        )
    };
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok());
    if declared.is_some_and(|n| n > sheets::max(kind)) {
        return Err(too_large());
    }
    let id = acct.id;
    let size = declared.unwrap_or(0) as i64;
    run(&st, move |a| a.file_room(id, size)).await?;
    take_all(&st, &[(Scope::Armory, &id.to_string())])?;
    let bytes = axum::body::to_bytes(body, sheets::max(kind))
        .await
        .map_err(|_| too_large())?;
    if bytes.is_empty() {
        return Err(ApiError::bad_request_text("The upload is empty."));
    }
    let checked = sheets::check(kind, q.sheet.as_deref(), &bytes)
        .map_err(|r| ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, r.code, r.message))?;
    let sha256 = site_link::proto::hex(&Sha256::digest(&bytes));
    let s = sha256.clone();
    let known = run(&st, move |a| a.armory_file_by_sha(&s)).await?;
    // New bytes are written aside first, recorded, then put in place: a name is served only
    // once it is whole, and a refusal leaves nothing behind.
    let (file, part) = match known {
        Some(name) => (name, None),
        None => {
            if !up.has_room(bytes.len() as u64) {
                tracing::warn!(target: "uploads", "an Armory file was refused: the disk is nearly full");
                return Err(
                    site_accounts::Error::UploadLimit(site_accounts::UploadLimit::Site).into(),
                );
            }
            let name =
                crate::uploads::random_name(checked.extension).ok_or_else(ApiError::internal)?;
            let part = up.armory_dir().join(format!(".part-{name}"));
            let (p, b) = (part.clone(), bytes.clone());
            tokio::task::spawn_blocking(move || crate::uploads::write_new(&p, &b))
                .await
                .map_err(|_| ApiError::internal())?
                .map_err(|e| {
                    tracing::error!(target: "uploads", "writing an Armory file: {e}");
                    ApiError::internal()
                })?;
            (name, Some(part))
        }
    };
    let new = NewFile {
        kind,
        name: q.name,
        made_by: q.made_by,
        sheet: checked.sheet.map(str::to_owned),
        size: bytes.len() as i64,
        sha256,
        file: file.clone(),
        credit,
    };
    let max = up.max();
    let saved = run(&st, move |a| a.save_file(id, &new, max)).await;
    let (item, kept) = match saved {
        Ok(k) => k,
        Err(e) => {
            if let Some(p) = &part {
                let _ = std::fs::remove_file(p);
            }
            return Err(e);
        }
    };
    if let Some(p) = part {
        if kept == file {
            if let Err(e) = std::fs::rename(&p, up.armory_dir().join(&file)) {
                tracing::error!(target: "uploads", "putting an Armory file in place: {e}");
                let _ = std::fs::remove_file(&p);
                let i = item.item.id.clone();
                run(&st, move |a| a.remove_armory_item(id, &i)).await.ok();
                return Err(ApiError::internal());
            }
        } else {
            // The same bytes were kept meanwhile under another name: that one serves them.
            let _ = std::fs::remove_file(&p);
        }
    }
    tracing::info!(target: "uploads", account = id, kind = kind.name(), size = item.item.size, "Armory file kept");
    Ok((StatusCode::CREATED, Json(item_json(&st, item)?)).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Rename {
    name: String,
}

/// `PATCH /api/me/armory/{id} {name}`: renames an item of any kind. A shared snapshot keeps its
/// old name until the item is shared again.
pub(crate) async fn rename(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(item): Path<String>,
    body: Result<Json<Rename>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    let Json(Rename { name }) = body.map_err(ApiError::bad_request)?;
    let id = writer(&st, &headers).await?;
    if !is_item_id(&item) {
        return Err(site_accounts::Error::NoSuchItem.into());
    }
    let item = run(&st, move |a| a.rename_armory_item(id, &item, &name)).await?;
    Ok(Json(item_json(&st, item)?))
}

/// `GET /api/me/armory/{id}/file`: a file item's bytes on the site's own origin, so its pages
/// can preview it and open a map in the editor. The same download as `/a/{file}`, which stays
/// for zones; `404 no_such_item` for a game mode, as for an item that is not the account's.
pub(crate) async fn file(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(item): Path<String>,
) -> ApiResult<Response> {
    let acct = session_account(&st, &headers).await?;
    if !is_item_id(&item) {
        return Err(site_accounts::Error::NoSuchItem.into());
    }
    let id = acct.id;
    let found = run(&st, move |a| a.armory_item(id, &item)).await?;
    let name = found.item.file.ok_or(site_accounts::Error::NoSuchItem)?;
    crate::uploads::armory_download(&st, &name)
        .await
        .ok_or_else(|| site_accounts::Error::NoSuchItem.into())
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
