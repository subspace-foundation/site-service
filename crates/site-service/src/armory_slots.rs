//! `/api/me/armory/slots`, `/api/me/armory/sets` and single icons: what a signed-in account wears
//! from its Armory, its sets, and the icons a single-icon item holds. The rules are in
//! [`site_accounts::armory_sets`]; this is the HTTP side. Every route needs a session; a set or
//! item that is not the caller's answers 404, as one that does not exist.

use std::collections::BTreeMap;

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use site_accounts::Error;
use site_accounts::armory_sets::{PER_SHIP, SET_NAME_MAX, SETS_PER_ACCOUNT, SHIP_SLOT};

use crate::armory::{is_item_id, writer};
use crate::{ApiError, ApiResult, AppState, run, session_account, sheets};

/// Whether `slot` names a slot: `ship`, `banner`, or a stock sheet other than the ship sheets.
fn is_slot(slot: &str) -> bool {
    slot == SHIP_SLOT
        || slot == "banner"
        || sheets::SHEETS
            .iter()
            .any(|s| s.name == slot && !s.name.starts_with("ship"))
}

fn json_of(v: impl serde::Serialize) -> ApiResult<Json<Value>> {
    Ok(Json(
        serde_json::to_value(v).map_err(|_| ApiError::internal())?,
    ))
}

fn item_id(id: &str) -> ApiResult<()> {
    if is_item_id(id) {
        Ok(())
    } else {
        Err(Error::NoSuchItem.into())
    }
}

fn set_id(id: &str) -> ApiResult<()> {
    if is_item_id(id) {
        Ok(())
    } else {
        Err(Error::NoSuchSet.into())
    }
}

/// `GET /api/me/armory/slots`: what the account wears (`slots`, `patches`, every single-icon
/// item's `cells`) and the rules (`per_ship` kinds, the ship count).
pub(crate) async fn slots(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let id = session_account(&st, &headers).await?.id;
    let w = run(&st, move |a| a.wearing(id)).await?;
    let mut v = serde_json::to_value(w).map_err(|_| ApiError::internal())?;
    v["rules"] = json!({ "per_ship": PER_SHIP, "ships": site_accounts::armory_sets::SHIPS });
    Ok(Json(v))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PutSlot {
    slot: String,
    #[serde(default)]
    ship: i64,
    item: Option<String>,
}

/// `PUT /api/me/armory/slots` `{ slot, ship, item }`: puts an item on a slot, or empties it with
/// `item: null`. Answers what the account now wears.
pub(crate) async fn put_slot(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Result<Json<PutSlot>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    let Json(PutSlot { slot, ship, item }) = body.map_err(ApiError::bad_request)?;
    let id = writer(&st, &headers).await?;
    if !is_slot(&slot) {
        return Err(ApiError::new(
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_item",
            "A slot is ship, banner, or the name of a stock sheet.",
        ));
    }
    if let Some(i) = &item {
        item_id(i)?;
    }
    json_of(run(&st, move |a| a.set_slot(id, &slot, ship, item.as_deref())).await?)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Cells {
    cells: Option<Vec<u16>>,
}

/// `PUT /api/me/armory/{id}/cells` `{ cells }`: the icons an item of the icons sheet holds
/// (`null` for the whole sheet). The item is taken off wherever it was worn.
pub(crate) async fn put_cells(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(item): Path<String>,
    body: Result<Json<Cells>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    let Json(Cells { cells }) = body.map_err(ApiError::bad_request)?;
    let id = writer(&st, &headers).await?;
    item_id(&item)?;
    json_of(
        run(&st, move |a| {
            a.set_armory_cells(id, &item, cells.as_deref())
        })
        .await?,
    )
}

/// `POST /api/me/armory/{id}/wear`: wears a single-icon item over the icons sheet.
pub(crate) async fn wear(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(item): Path<String>,
) -> ApiResult<Json<Value>> {
    let id = writer(&st, &headers).await?;
    item_id(&item)?;
    json_of(run(&st, move |a| a.wear_patch(id, &item)).await?)
}

/// `POST /api/me/armory/{id}/off`: takes a worn single-icon item off.
pub(crate) async fn off(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(item): Path<String>,
) -> ApiResult<Json<Value>> {
    let id = writer(&st, &headers).await?;
    item_id(&item)?;
    json_of(run(&st, move |a| a.take_off_patch(id, &item)).await?)
}

/// `GET /api/me/armory/sets`: the account's sets, oldest first, and the limits.
pub(crate) async fn sets(State(st): State<AppState>, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let id = session_account(&st, &headers).await?.id;
    let sets = run(&st, move |a| a.armory_sets(id)).await?;
    Ok(Json(json!({
        "sets": sets,
        "limits": { "sets": SETS_PER_ACCOUNT, "name_chars": SET_NAME_MAX },
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Name {
    name: String,
}

/// `POST /api/me/armory/sets` `{ name }`: a new, empty set. `201` with the set.
pub(crate) async fn new_set(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Result<Json<Name>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(Name { name }) = body.map_err(ApiError::bad_request)?;
    let id = writer(&st, &headers).await?;
    let set = run(&st, move |a| a.new_set(id, &name)).await?;
    Ok((StatusCode::CREATED, json_of(set)?).into_response())
}

/// `PATCH /api/me/armory/sets/{id}` `{ name }`: renames a set.
pub(crate) async fn rename_set(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(set): Path<String>,
    body: Result<Json<Name>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    let Json(Name { name }) = body.map_err(ApiError::bad_request)?;
    let id = writer(&st, &headers).await?;
    set_id(&set)?;
    json_of(run(&st, move |a| a.rename_set(id, &set, &name)).await?)
}

/// `DELETE /api/me/armory/sets/{id}`: removes a set; its items stay. `204`.
pub(crate) async fn remove_set(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(set): Path<String>,
) -> ApiResult<StatusCode> {
    let id = writer(&st, &headers).await?;
    set_id(&set)?;
    run(&st, move |a| a.remove_set(id, &set)).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Put {
    item: String,
    #[serde(rename = "in")]
    put: bool,
}

/// `PUT /api/me/armory/sets/{id}/items` `{ item, in }`: puts an item at the end of the set (out
/// of any other) with `in: true`, or takes it out with `in: false`. Answers the set.
pub(crate) async fn put_item(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(set): Path<String>,
    body: Result<Json<Put>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    let Json(Put { item, put }) = body.map_err(ApiError::bad_request)?;
    let id = writer(&st, &headers).await?;
    set_id(&set)?;
    item_id(&item)?;
    json_of(run(&st, move |a| a.put_in_set(id, &set, &item, put)).await?)
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(crate) struct Apply {
    #[serde(default)]
    ships: BTreeMap<String, i64>,
    #[serde(default)]
    preview: bool,
}

/// `POST /api/me/armory/sets/{id}/apply` `{ ships?, preview? }`: wears the set, or with
/// `preview: true` only says what it would do. `ships` chooses the ship (1 to 8, 0 to leave it
/// out) for a ship item of the set.
pub(crate) async fn apply(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(set): Path<String>,
    body: Result<Json<Apply>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    let Json(Apply { ships, preview }) = body.map_err(ApiError::bad_request)?;
    let id = writer(&st, &headers).await?;
    set_id(&set)?;
    json_of(run(&st, move |a| a.apply_set(id, &set, &ships, preview)).await?)
}
