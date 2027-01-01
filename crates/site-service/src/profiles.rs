//! Pilot profiles and their walls over HTTP. The rules are in [`site_accounts::profiles`].
//!
//! - `GET /api/profiles/{name}`, `/avatar` and `/wall` are public, limited per client address.
//!   They never carry an email address, an account id, sign-in times or the account's other pilot
//!   names. A hidden profile reads as missing, except to its owner and the site's admins.
//! - Signed-in accounts save their own profiles, and leave and remove wall messages.
//! - The site's admins (`SITE_ADMINS`) are the profiles' staff: they clear bios, hide and show
//!   profiles (`/api/admin/profiles/{name}`, the plain 404 to anyone else, as the Foundry's admin
//!   routes are) and remove any wall message. Staff actions are logged under the `admin` target.
//! - Everything is plain text; pages insert it as text.

use axum::Json;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use site_accounts::profiles::{AvatarChoice, MAX_BIO, MAX_WALL, Profile, WallPost};
use site_accounts::{Account, Error};

use crate::ratelimit::Scope;
use crate::{
    ApiError, ApiResult, AppState, ClientIp, run, session_account, session_token, take_all,
};

/// Longer than any pilot name: such a path names nobody, and is not looked up.
const NAME_PATH_MAX: usize = 64;

async fn viewer(st: &AppState, headers: &HeaderMap) -> Option<Account> {
    let t = session_token(st, headers)?;
    run(st, move |a| a.account_for_session(&t)).await.ok()
}

fn checked_name(name: &str) -> Result<String, ApiError> {
    if name.chars().count() > NAME_PATH_MAX || name.chars().any(char::is_control) {
        return Err(Error::NoSuchPilot.into());
    }
    Ok(name.to_owned())
}

/// A profile as JSON. `avatar` says only whether there is one (its image is at `/avatar`): the
/// Armory item's id would say which profiles share an account. Its owner also gets `avatar_id`
/// and `choices`, the ship graphics it may pick.
fn profile_json(p: &Profile, staff: bool, choices: Option<&[AvatarChoice]>) -> Value {
    let mut v = json!({
        "name": p.name,
        "since": p.since,
        "bio": p.bio,
        "avatar": p.avatar.is_some(),
        "show": {"contribs": p.show_contribs, "arenas": p.show_arenas},
        "hidden": p.hidden,
        "mine": p.mine,
        "staff": staff,
        "max": {"bio": MAX_BIO},
    });
    if let Some(c) = choices {
        v["avatar_id"] = json!(p.avatar);
        v["choices"] = json!(c);
    }
    v
}

fn post_json(p: &WallPost) -> Value {
    json!({
        "id": p.id,
        "author": p.author,
        "author_linked": p.author_linked,
        "text": p.text,
        "created_at": p.created_at,
        "parent_id": p.parent_id,
        "mentions": p.mentions,
        "replies": p.replies.iter().map(post_json).collect::<Vec<_>>(),
        "can_remove": p.can_remove,
    })
}

/// The profile with, for its owner, the avatar choices.
async fn answer_profile(
    st: &AppState,
    p: Profile,
    viewer: Option<i64>,
    staff: bool,
) -> ApiResult<Json<Value>> {
    let choices = match (p.mine, viewer) {
        (true, Some(id)) => Some(run(st, move |a| a.avatar_choices(id)).await?),
        _ => None,
    };
    Ok(Json(profile_json(&p, staff, choices.as_deref())))
}

/// `GET /api/profiles/{name}`: a pilot's public profile.
pub(crate) async fn get_profile(
    State(st): State<AppState>,
    headers: HeaderMap,
    ip: ClientIp,
    Path(name): Path<String>,
) -> ApiResult<Json<Value>> {
    take_all(&st, &[(Scope::PublicProfiles, &ip.key())])?;
    let name = checked_name(&name)?;
    let me = viewer(&st, &headers).await;
    let staff = me.as_ref().is_some_and(|a| st.0.admins.is_admin(a));
    let id = me.as_ref().map(|a| a.id);
    let p = run(&st, move |a| a.profile(&name, id, staff)).await?;
    answer_profile(&st, p, id, staff).await
}

/// `GET /api/profiles/{name}/avatar`: the avatar's image, a ship sheet from the pilot's Armory.
pub(crate) async fn avatar(
    State(st): State<AppState>,
    headers: HeaderMap,
    ip: ClientIp,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    take_all(&st, &[(Scope::PublicProfiles, &ip.key())])?;
    let name = checked_name(&name)?;
    let me = viewer(&st, &headers).await;
    let staff = me.as_ref().is_some_and(|a| st.0.admins.is_admin(a));
    let id = me.as_ref().map(|a| a.id);
    let file = run(&st, move |a| a.avatar_file(&name, id, staff))
        .await?
        .ok_or(Error::NoSuchPilot)?;
    let mut res = crate::uploads::armory_download(&st, &file)
        .await
        .ok_or(Error::NoSuchPilot)?;
    // Named for what it is, not by the Armory's file name.
    let ext = file.rsplit_once('.').map_or("bin", |(_, e)| e);
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"avatar.{ext}\"")) {
        res.headers_mut().insert(header::CONTENT_DISPOSITION, v);
    }
    // Asked again each time, so a new avatar or a hide shows at once, and never kept by a shared
    // cache: a hidden profile's avatar goes only to its owner and staff.
    let h = res.headers_mut();
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, no-cache"),
    );
    h.insert(header::VARY, HeaderValue::from_static("Cookie"));
    Ok(res)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WallQuery {
    #[serde(default)]
    before: Option<i64>,
}

/// `GET /api/profiles/{name}/wall[?before=<id>]`: a page of the wall, newest first.
pub(crate) async fn get_wall(
    State(st): State<AppState>,
    headers: HeaderMap,
    ip: ClientIp,
    Path(name): Path<String>,
    query: Result<Query<WallQuery>, QueryRejection>,
) -> ApiResult<Json<Value>> {
    take_all(&st, &[(Scope::PublicProfiles, &ip.key())])?;
    let Query(q) =
        query.map_err(|_| ApiError::bad_request_text("The wall takes ?before=<message id>."))?;
    let name = checked_name(&name)?;
    let me = viewer(&st, &headers).await;
    let staff = me.as_ref().is_some_and(|a| st.0.admins.is_admin(a));
    let id = me.as_ref().map(|a| a.id);
    let (posts, more) = run(&st, move |a| a.wall(&name, id, staff, q.before)).await?;
    Ok(Json(json!({
        "posts": posts.iter().map(post_json).collect::<Vec<_>>(),
        "more": more,
        "can_post": me.is_some(),
        "max": MAX_WALL,
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PostBody {
    text: String,
    #[serde(default)]
    reply_to: Option<i64>,
    /// Which of the account's pilot names to write as; its first when left out.
    #[serde(default, rename = "as")]
    as_name: Option<String>,
}

/// `POST /api/profiles/{name}/wall`: leaves a message, or a reply, on the wall.
pub(crate) async fn post_wall(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    body: Result<Json<PostBody>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    let Json(b) = body.map_err(ApiError::bad_request)?;
    let name = checked_name(&name)?;
    let me = session_account(&st, &headers).await?;
    let staff = st.0.admins.is_admin(&me);
    let who = me.id;
    let p = run(&st, move |a| {
        a.post_on_wall(who, &name, b.as_name.as_deref(), &b.text, b.reply_to, staff)
    })
    .await?;
    Ok(Json(json!({"message": "Posted.", "post": post_json(&p)})))
}

/// `DELETE /api/profiles/{name}/wall/{id}`: removes a message (its author, the wall's owner or
/// staff).
pub(crate) async fn remove_wall_post(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((name, id)): Path<(String, String)>,
) -> ApiResult<StatusCode> {
    let name = checked_name(&name)?;
    let id: i64 = id.parse().map_err(|_| ApiError::from(Error::NoSuchPost))?;
    let me = session_account(&st, &headers).await?;
    take_all(&st, &[(Scope::WallRemovals, &me.id.to_string())])?;
    let staff = st.0.admins.is_admin(&me);
    let (who, wall) = (me.id, name.clone());
    run(&st, move |a| a.remove_wall_post(who, &wall, id, staff)).await?;
    if staff {
        tracing::info!(target: "admin", account = me.id, post = id, "wall message removed");
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SaveBody {
    name: String,
    #[serde(default)]
    bio: String,
    #[serde(default)]
    avatar: Option<String>,
    #[serde(default = "yes")]
    show_contribs: bool,
    #[serde(default = "yes")]
    show_arenas: bool,
}

fn yes() -> bool {
    true
}

/// `POST /api/me/profile`: the owner saves the profile of one of its pilot names.
pub(crate) async fn save_profile(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Result<Json<SaveBody>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    let Json(b) = body.map_err(ApiError::bad_request)?;
    let me = session_account(&st, &headers).await?;
    take_all(&st, &[(Scope::ProfileWrites, &me.id.to_string())])?;
    let staff = st.0.admins.is_admin(&me);
    let who = me.id;
    let p = run(&st, move |a| {
        a.save_profile(
            who,
            &b.name,
            &b.bio,
            b.avatar.as_deref(),
            b.show_contribs,
            b.show_arenas,
        )
    })
    .await?;
    answer_profile(&st, p, Some(who), staff).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ModerateBody {
    #[serde(default)]
    clear_bio: bool,
    #[serde(default)]
    hidden: Option<bool>,
}

/// `POST /api/admin/profiles/{name}`: an admin clears a bio and/or hides or shows a profile.
pub(crate) async fn moderate(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    body: Result<Json<ModerateBody>, JsonRejection>,
) -> Response {
    let admin = match viewer(&st, &headers).await {
        Some(a) if st.0.admins.is_admin(&a) => a,
        _ => return crate::not_found().await.into_response(),
    };
    if let Err(e) = take_all(&st, &[(Scope::ProfileModeration, &admin.id.to_string())]) {
        return e.into_response();
    }
    let Ok(Json(b)) = body else {
        return ApiError::bad_request_text(
            "Moderation is {\"clear_bio\": true or false, \"hidden\": true or false}.",
        )
        .into_response();
    };
    let name = match checked_name(&name) {
        Ok(n) => n,
        Err(e) => return e.into_response(),
    };
    let n = name.clone();
    match run(&st, move |a| a.moderate_profile(&n, b.clear_bio, b.hidden)).await {
        Ok(p) => {
            tracing::info!(target: "admin", account = admin.id, pilot = %p.name,
                clear_bio = b.clear_bio, hidden = ?b.hidden, "profile moderated");
            Json(profile_json(&p, true, None)).into_response()
        }
        Err(e) => e.into_response(),
    }
}
