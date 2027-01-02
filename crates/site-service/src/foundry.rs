//! The Foundry over HTTP: sharing from the Armory, the public listing, keeping a copy, reports,
//! and the staff routes. The rules are in [`site_accounts::foundry`].
//!
//! - The owner's routes are under `/api/me/armory/{id}/share` and take from the account's Armory
//!   bucket, as other Armory changes do.
//! - `/api/foundry` is public, limited per client address; a signed-in viewer is also told which
//!   items are its own and which it kept.
//! - `/api/admin/foundry/...` is for the site's admins only. Anyone else gets the plain 404 of a
//!   path that does not exist, as for the admin pages.

use axum::Json;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use site_accounts::armory::Kind;
use site_accounts::foundry::{
    Filter, NOTE_MAX, PAGE, REASONS, SEARCH_WORD_CHARS, SEARCH_WORDS, Sort, search_words,
};
use site_accounts::{Account, Error};

use crate::ratelimit::Scope;
use crate::{
    ApiError, ApiResult, AppState, ClientIp, run, session_account, session_token, take_all,
};

/// Whether `id` could be an item, Foundry or report id (16 base64url characters), so nothing
/// else reaches the database.
pub(crate) fn is_id(id: &str) -> bool {
    id.len() == 16
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The signed-in account, if the request has a good session; never an error.
async fn viewer(st: &AppState, headers: &HeaderMap) -> Option<Account> {
    let t = session_token(st, headers)?;
    run(st, move |a| a.account_for_session(&t)).await.ok()
}

/// The account a change is for, after its Armory bucket is taken.
async fn writer(st: &AppState, headers: &HeaderMap, scope: Scope) -> ApiResult<i64> {
    let acct = session_account(st, headers).await?;
    take_all(st, &[(scope, &acct.id.to_string())])?;
    Ok(acct.id)
}

// --- the owner's -------------------------------------------------------------------------------

/// `POST /api/me/armory/{id}/share`: shares an Armory item, or shares it again.
pub(crate) async fn share(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(item): Path<String>,
) -> ApiResult<Json<Value>> {
    let id = writer(&st, &headers, Scope::Armory).await?;
    if !is_id(&item) {
        return Err(Error::NoSuchItem.into());
    }
    let shared = run(&st, move |a| a.share(id, &item)).await?;
    Ok(Json(json!(shared)))
}

/// `DELETE /api/me/armory/{id}/share`: stops sharing an Armory item.
pub(crate) async fn unshare(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(item): Path<String>,
) -> ApiResult<StatusCode> {
    let id = writer(&st, &headers, Scope::Armory).await?;
    if !is_id(&item) {
        return Err(Error::NoSuchItem.into());
    }
    run(&st, move |a| a.unshare(id, &item)).await?;
    Ok(StatusCode::NO_CONTENT)
}

// --- public ------------------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListQuery {
    kind: Option<String>,
    feature: Option<String>,
    made_by: Option<String>,
    q: Option<String>,
    sort: Option<String>,
    page: Option<i64>,
}

/// The longest search the listing reads, in characters.
const SEARCH_CHARS: usize = 200;

/// `GET /api/foundry[?kind=&feature=&made_by=&q=&sort=&page=]`: the public listing, newest share
/// first. `made_by` keeps what one pilot made (a pilot profile's Foundry contributions); `q` keeps
/// the items with a word starting with each word searched, in their name or their maker's;
/// `sort=kept` puts the most kept first.
pub(crate) async fn list(
    State(st): State<AppState>,
    headers: HeaderMap,
    ip: ClientIp,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> ApiResult<Json<Value>> {
    take_all(&st, &[(Scope::PublicFoundry, &ip.key())])?;
    let Query(q) = query.map_err(|_| {
        ApiError::bad_request_text(
            "The listing takes ?kind=mode, ?feature=<bundle id>, ?made_by=<pilot name>, ?q=<words>, ?sort=new or kept, and ?page=<n>.",
        )
    })?;
    let kind = match q.kind.as_deref() {
        None | Some("") => None,
        Some(k) => Some(Kind::parse(k).ok_or_else(|| {
            ApiError::bad_request_text("A kind is mode, map, tileset, graphic or banner.")
        })?),
    };
    let feature = q.feature.filter(|f| !f.is_empty());
    if feature.as_deref().is_some_and(|f| {
        f.len() > 64
            || !f
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b".-_".contains(&b))
    }) {
        return Err(ApiError::bad_request_text("That is not a bundle id."));
    }
    let made_by = q.made_by;
    if made_by.as_deref().is_some_and(|m| {
        let n = m.trim().chars().count();
        !(site_accounts::rules::NAME_MIN..=site_accounts::rules::NAME_MAX).contains(&n)
            || m.chars().any(char::is_control)
    }) {
        return Err(ApiError::bad_request_text(&format!(
            "A maker is a pilot name, {} to {} characters.",
            site_accounts::rules::NAME_MIN,
            site_accounts::rules::NAME_MAX
        )));
    }
    let search = q.q.unwrap_or_default();
    let words = (search.chars().count() <= SEARCH_CHARS)
        .then(|| search_words(&search))
        .flatten()
        .ok_or_else(|| {
            ApiError::bad_request_text(&format!(
                "A search is at most {SEARCH_WORDS} words of up to {SEARCH_WORD_CHARS} letters or digits each."
            ))
        })?;
    let sort = match q.sort.as_deref() {
        None | Some("") => Sort::New,
        Some(s) => {
            Sort::parse(s).ok_or_else(|| ApiError::bad_request_text("A sort is new or kept."))?
        }
    };
    let page = q.page.unwrap_or(1);
    if page < 1 {
        return Err(ApiError::bad_request_text("Pages count from 1."));
    }
    let me = viewer(&st, &headers).await.map(|a| a.id);
    let (items, next) = run(&st, move |a| {
        a.foundry_search(
            &Filter {
                kind,
                feature: feature.as_deref(),
                made_by: made_by.as_deref(),
                words: &words,
                sort,
            },
            page,
            me,
        )
    })
    .await?;
    Ok(Json(crate::armory::with_urls(
        &st,
        json!({"items": items, "page": page, "next": next, "per_page": PAGE}),
    )))
}

/// `GET /api/foundry/pilots`: everyone who shared something in the listing, A to Z, with how many
/// items each (pilot names only). A name's count is what `?made_by=` lists for it.
pub(crate) async fn pilots(State(st): State<AppState>, ip: ClientIp) -> ApiResult<Json<Value>> {
    take_all(&st, &[(Scope::PublicFoundry, &ip.key())])?;
    let pilots = run(&st, |a| a.foundry_pilots()).await?;
    Ok(Json(json!({ "pilots": pilots })))
}

/// `GET /api/foundry/{fid}`: one shared item, with what it holds.
pub(crate) async fn view(
    State(st): State<AppState>,
    headers: HeaderMap,
    ip: ClientIp,
    Path(fid): Path<String>,
) -> ApiResult<Json<Value>> {
    take_all(&st, &[(Scope::PublicFoundry, &ip.key())])?;
    if !is_id(&fid) {
        return Err(Error::NotShared.into());
    }
    let me = viewer(&st, &headers).await.map(|a| a.id);
    let item = run(&st, move |a| a.foundry_view(&fid, me)).await?;
    Ok(Json(crate::armory::with_urls(&st, json!(item))))
}

/// `GET /api/foundry/{fid}/file`: a shared file's bytes on the site's own origin, for previews.
/// The same download as `/a/{file}`; `404 not_shared` for a game mode, as for an item that is not
/// shared, is under review or was taken down.
pub(crate) async fn file(
    State(st): State<AppState>,
    headers: HeaderMap,
    ip: ClientIp,
    Path(fid): Path<String>,
) -> ApiResult<Response> {
    take_all(&st, &[(Scope::PublicFoundry, &ip.key())])?;
    if !is_id(&fid) {
        return Err(Error::NotShared.into());
    }
    let me = viewer(&st, &headers).await.map(|a| a.id);
    let item = run(&st, move |a| a.foundry_view(&fid, me)).await?;
    let name = item.file.ok_or(Error::NotShared)?;
    crate::uploads::armory_download(&st, &name)
        .await
        .ok_or_else(|| Error::NotShared.into())
}

// --- signed in ---------------------------------------------------------------------------------

/// `POST /api/foundry/{fid}/keep`: keeps a copy in the account's Armory. `201` with the copy.
pub(crate) async fn keep(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(fid): Path<String>,
) -> ApiResult<Response> {
    let id = writer(&st, &headers, Scope::Armory).await?;
    if !is_id(&fid) {
        return Err(Error::NotShared.into());
    }
    let copy = run(&st, move |a| a.keep(id, &fid)).await?;
    Ok((
        StatusCode::CREATED,
        Json(crate::armory::with_urls(&st, json!(copy))),
    )
        .into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReportBody {
    reason: String,
    #[serde(default)]
    note: String,
}

/// `POST /api/foundry/{fid}/report`: reports a shared item. `202`: staff will look at it.
pub(crate) async fn report(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(fid): Path<String>,
    body: Result<Json<ReportBody>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(b) = body.map_err(ApiError::bad_request)?;
    let id = writer(&st, &headers, Scope::Report).await?;
    if !is_id(&fid) {
        return Err(Error::NotShared.into());
    }
    run(&st, move |a| a.report(id, &fid, &b.reason, &b.note)).await?;
    Ok((StatusCode::ACCEPTED, Json(json!({"status": "reported"}))).into_response())
}

// --- staff -------------------------------------------------------------------------------------

/// The signed-in admin, or the plain 404 everyone else gets.
async fn staff(st: &AppState, headers: &HeaderMap) -> Result<Account, Response> {
    match viewer(st, headers).await {
        Some(a) if st.0.admins.is_admin(&a) => Ok(a),
        _ => Err(crate::not_found().await.into_response()),
    }
}

/// `GET /api/admin/foundry/reports`: every shared item with open reports, with them.
pub(crate) async fn reports(State(st): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(no) = staff(&st, &headers).await {
        return no;
    }
    match run(&st, |a| a.open_reports()).await {
        Ok(items) => Json(crate::armory::with_urls(
            &st,
            json!({"items": items, "reasons": REASONS}),
        ))
        .into_response(),
        Err(e) => e.into_response(),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TakedownBody {
    reason: String,
    #[serde(default)]
    remove_copies: bool,
}

/// `POST /api/admin/foundry/{fid}/takedown`: takes a shared item down.
pub(crate) async fn takedown(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(fid): Path<String>,
    body: Result<Json<TakedownBody>, JsonRejection>,
) -> Response {
    let admin = match staff(&st, &headers).await {
        Ok(a) => a,
        Err(no) => return no,
    };
    let Ok(Json(b)) = body else {
        return ApiError::bad_request_text(&format!(
            "A takedown is {{\"reason\": <up to {NOTE_MAX} characters>, \"remove_copies\": true or false}}."
        ))
        .into_response();
    };
    if !is_id(&fid) {
        return ApiError::from(Error::NotShared).into_response();
    }
    let (by, f, copies) = (admin.id, fid.clone(), b.remove_copies);
    match run(&st, move |a| a.take_down(by, &f, &b.reason, copies)).await {
        Ok(removed) => {
            tracing::info!(target: "admin", account = admin.id, item = %fid, removed_copies = removed,
                "foundry item taken down");
            Json(json!({"removed_copies": removed})).into_response()
        }
        Err(e) => e.into_response(),
    }
}

/// `POST /api/admin/foundry/reports/{rid}/dismiss`: dismisses one open report.
pub(crate) async fn dismiss(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(rid): Path<String>,
) -> Response {
    let admin = match staff(&st, &headers).await {
        Ok(a) => a,
        Err(no) => return no,
    };
    if !is_id(&rid) {
        return ApiError::from(Error::NoSuchReport).into_response();
    }
    let (by, r) = (admin.id, rid.clone());
    match run(&st, move |a| a.dismiss_report(by, &r)).await {
        Ok(()) => {
            tracing::info!(target: "admin", account = admin.id, report = %rid, "foundry report dismissed");
            StatusCode::NO_CONTENT.into_response()
        }
        Err(e) => e.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_id_shaped_paths_reach_the_database() {
        assert!(is_id("AbCd-_0123456789"));
        for id in ["", "short", "AbCd-_01234567890", "../../../etc/pass"] {
            assert!(!is_id(id), "{id}");
        }
    }
}
