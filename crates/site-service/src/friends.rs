//! Friends over HTTP. The rules are in [`site_accounts::friends`].
//!
//! - `GET /api/me/friends`: the signed-in account's friends and requests, each with the two names
//!   it joins. Nothing about a pilot goes to anyone but its friends and the names it asked or was
//!   asked by, and never which other names share its account.
//! - `POST /api/me/friends {name, as?}` asks a name to be friends, or accepts its request;
//!   `DELETE /api/me/friends/{name}[?as=]` ends a friendship, or withdraws or turns down a request.
//! - Where a friend is online is not known yet: each friend's `online`, `zone` and `arena` are
//!   `null`, "offline or unknown", until linked zones share it.

use axum::Json;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use serde::Deserialize;
use serde_json::{Value, json};
use site_accounts::Error;
use site_accounts::friends::{
    FriendAdd, FriendLine, FriendList, FriendRemove, MAX_FRIENDS, MAX_WAITING,
};

use crate::ratelimit::Scope;
use crate::{ApiError, ApiResult, AppState, run, session_account, take_all};

/// Longer than any pilot name: such a name names nobody, and is not looked up.
const NAME_MAX: usize = 64;

fn checked(name: &str) -> Result<String, ApiError> {
    if name.chars().count() > NAME_MAX || name.chars().any(char::is_control) {
        return Err(Error::NoSuchPilot.into());
    }
    Ok(name.to_owned())
}

fn checked_as(as_name: Option<String>) -> Result<Option<String>, ApiError> {
    match as_name {
        Some(n) if n.chars().count() > NAME_MAX || n.chars().any(char::is_control) => {
            Err(Error::NotYourName.into())
        }
        other => Ok(other),
    }
}

fn request_json(l: &FriendLine) -> Value {
    json!({"name": l.name, "as": l.as_name, "since": l.since})
}

fn list_json(l: &FriendList) -> Value {
    json!({
        "friends": l.friends.iter().map(|f| json!({
            "name": f.name,
            "as": f.as_name,
            "since": f.since,
            "online": null,
            "zone": null,
            "arena": null,
        })).collect::<Vec<_>>(),
        "incoming": l.incoming.iter().map(request_json).collect::<Vec<_>>(),
        "outgoing": l.outgoing.iter().map(request_json).collect::<Vec<_>>(),
        "max": {"friends": MAX_FRIENDS, "waiting": MAX_WAITING},
    })
}

/// `GET /api/me/friends`: the account's friends and requests.
pub(crate) async fn list(State(st): State<AppState>, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let me = session_account(&st, &headers).await?;
    let id = me.id;
    let l = run(&st, move |a| a.friends(id)).await?;
    Ok(Json(list_json(&l)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AddBody {
    name: String,
    /// Which of the account's pilot names to be friends as.
    #[serde(default, rename = "as")]
    as_name: Option<String>,
}

/// `POST /api/me/friends`: asks a name to be friends, or accepts its request.
pub(crate) async fn add(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Result<Json<AddBody>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    let me = session_account(&st, &headers).await?;
    let Json(b) = body.map_err(ApiError::bad_request)?;
    let name = checked(&b.name)?;
    let as_name = checked_as(b.as_name)?;
    take_all(&st, &[(Scope::FriendAdds, &me.id.to_string())])?;
    let id = me.id;
    let (c, l) = run(&st, move |a| {
        let c = a.add_friend(id, &name, as_name.as_deref())?;
        Ok((c, a.friends(id)?))
    })
    .await?;
    let (state, message) = match c.outcome {
        FriendAdd::Asked => ("asked", format!("Asked {} to be friends.", c.name)),
        FriendAdd::AlreadyAsked => (
            "asked",
            format!("You have already asked {}; no answer yet.", c.name),
        ),
        FriendAdd::Friends => ("friends", format!("You and {} are now friends.", c.name)),
        FriendAdd::AlreadyFriends => (
            "friends",
            format!("You and {} are already friends.", c.name),
        ),
    };
    Ok(Json(json!({
        "message": message,
        "state": state,
        "name": c.name,
        "as": c.as_name,
        "list": list_json(&l),
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RemoveQuery {
    #[serde(default, rename = "as")]
    as_name: Option<String>,
}

/// `DELETE /api/me/friends/{name}`: ends a friendship, or withdraws or turns down a request.
pub(crate) async fn remove(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    query: Result<Query<RemoveQuery>, QueryRejection>,
) -> ApiResult<Json<Value>> {
    let me = session_account(&st, &headers).await?;
    let Query(q) = query
        .map_err(|_| ApiError::bad_request_text("Removing a friend takes ?as=<pilot name>."))?;
    let name = checked(&name)?;
    let as_name = checked_as(q.as_name)?;
    take_all(&st, &[(Scope::FriendRemovals, &me.id.to_string())])?;
    let id = me.id;
    let (c, l) = run(&st, move |a| {
        let c = a.remove_friend(id, &name, as_name.as_deref())?;
        Ok((c, a.friends(id)?))
    })
    .await?;
    let FriendRemove {
        ended,
        withdrawn,
        declined,
    } = c.outcome;
    let message = if ended > 0 {
        format!("You and {} are no longer friends.", c.name)
    } else if withdrawn > 0 {
        format!("Your request to {} is withdrawn.", c.name)
    } else if declined > 0 {
        format!("You turned down {}'s request.", c.name)
    } else {
        // remove_friend refuses when nothing was there.
        format!("Nothing between you and {}.", c.name)
    };
    Ok(Json(json!({
        "message": message,
        "ended": ended,
        "withdrawn": withdrawn,
        "declined": declined,
        "list": list_json(&l),
    })))
}
