//! The features board over HTTP, under `/api/board`. The rules are in [`site_accounts::board`].
//!
//! - `GET /api/board` is public, limited per client address: the whole board (it stays small),
//!   the milestone path, and what the viewer may do.
//! - Signed-in accounts suggest and vote. The site's admins (`SITE_ADMINS`) are the board's
//!   staff: they edit any card, move, merge and remove cards, and keep the milestone path. Anyone
//!   else asking for a staff action is told it is for staff (`staff_only`): the board says openly
//!   who its staff are, so there is nothing to hide.
//! - Staff actions are logged under the `admin` target, as the Foundry's are.
//! - Everything is plain text; pages insert it as text.

use axum::Json;
use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::http::HeaderMap;
use serde::Deserialize;
use serde_json::{Value, json};
use site_accounts::board::{self, Card, MAX_BODY, MAX_MILESTONES, MAX_NOTE, MAX_TITLE};
use site_accounts::store::Milestone;
use site_accounts::{Account, Error};

use crate::ratelimit::Scope;
use crate::{
    ApiError, ApiResult, AppState, ClientIp, run, session_account, session_token, take_all,
};

/// A card as JSON, for a viewer who is staff or not.
fn card_json(c: &Card, staff: bool) -> Value {
    json!({
        "id": c.id,
        "title": c.title,
        "body": c.body,
        "author": c.author,
        "status": c.status,
        "note": c.note,
        "created": c.created_at,
        "updated": c.updated_at,
        "up": c.up,
        "down": c.down,
        "net": c.net(),
        "myVote": c.my_vote,
        "merged": c.merged.iter().map(|(id, title)| json!({"id": id, "title": title})).collect::<Vec<_>>(),
        "canEdit": c.can_edit(staff),
        "canVote": c.can_vote(),
    })
}

fn milestones_json(list: &[Milestone]) -> Value {
    json!(list)
}

/// The account's first pilot name, the one the board shows for it.
fn shown_name(a: &Account) -> Option<&str> {
    a.names.first().map(|n| n.name.as_str())
}

/// `GET /api/board`: the board, the milestone path, and what the viewer may do.
pub(crate) async fn get_board(
    State(st): State<AppState>,
    headers: HeaderMap,
    ip: ClientIp,
) -> ApiResult<Json<Value>> {
    take_all(&st, &[(Scope::PublicBoard, &ip.key())])?;
    let me = match session_token(&st, &headers) {
        Some(t) => run(&st, move |a| a.account_for_session(&t)).await.ok(),
        None => None,
    };
    let staff = me.as_ref().is_some_and(|a| st.0.admins.is_admin(a));
    let id = me.as_ref().map(|a| a.id);
    let (cards, milestones) = run(&st, move |a| {
        Ok((a.board_cards(id)?, a.board_milestones()?))
    })
    .await?;
    Ok(Json(json!({
        "me": me.as_ref().and_then(shown_name),
        "staff": staff,
        "columns": board::COLUMNS,
        "cards": cards.iter().map(|c| card_json(c, staff)).collect::<Vec<_>>(),
        "milestones": milestones_json(&milestones),
        "max": {"title": MAX_TITLE, "body": MAX_BODY, "note": MAX_NOTE, "milestones": MAX_MILESTONES},
    })))
}

/// The signed-in account and whether it is staff.
async fn actor(st: &AppState, headers: &HeaderMap) -> ApiResult<(Account, bool)> {
    let a = session_account(st, headers).await?;
    let staff = st.0.admins.is_admin(&a);
    Ok((a, staff))
}

/// A staff action, for the log.
fn staff_log(a: &Account, what: &str) {
    tracing::info!(target: "admin", account = a.id, "features board: {what}");
}

/// `{message, card}`, with the card as `viewer` now sees it (`null` once it is off the board).
async fn answer(
    st: &AppState,
    message: &str,
    id: i64,
    viewer: i64,
    staff: bool,
) -> ApiResult<Json<Value>> {
    let card = run(st, move |a| a.board_card(id, Some(viewer))).await?;
    Ok(Json(json!({
        "message": message,
        "card": card.map(|c| card_json(&c, staff)),
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SuggestBody {
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    status: Option<String>,
}

/// `POST /api/board`: a new suggestion (staff may give it a column).
pub(crate) async fn suggest(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Result<Json<SuggestBody>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    let Json(b) = body.map_err(ApiError::bad_request)?;
    let (me, staff) = actor(&st, &headers).await?;
    let who = me.id;
    let id = run(&st, move |a| {
        a.board_suggest(who, &b.title, &b.body, staff, b.status.as_deref())
    })
    .await?;
    if staff {
        staff_log(&me, &format!("added card #{id}"));
    }
    answer(&st, "Thanks: it's on the board.", id, who, staff).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct VoteBody {
    id: i64,
    vote: i64,
}

/// `POST /api/board/vote`: 1 up, -1 down, 0 takes the vote back.
pub(crate) async fn vote(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Result<Json<VoteBody>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    let Json(b) = body.map_err(ApiError::bad_request)?;
    let (me, staff) = actor(&st, &headers).await?;
    take_all(&st, &[(Scope::BoardVotes, &me.id.to_string())])?;
    let who = me.id;
    run(&st, move |a| a.board_vote(who, b.id, b.vote)).await?;
    let msg = if b.vote == 0 {
        "Vote taken back."
    } else {
        "Voted."
    };
    answer(&st, msg, b.id, who, staff).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct EditBody {
    id: i64,
    title: String,
    #[serde(default)]
    body: String,
}

/// `POST /api/board/edit`: new words for a card (its author while under review, staff any time).
pub(crate) async fn edit(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Result<Json<EditBody>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    let Json(b) = body.map_err(ApiError::bad_request)?;
    let (me, staff) = actor(&st, &headers).await?;
    let (who, id) = (me.id, b.id);
    run(&st, move |a| {
        a.board_edit(who, id, &b.title, &b.body, staff)
    })
    .await?;
    if staff {
        staff_log(&me, &format!("edited card #{id}"));
    }
    answer(&st, "Saved.", id, who, staff).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MoveBody {
    id: i64,
    status: String,
    #[serde(default)]
    note: String,
}

/// `POST /api/board/move`: staff put a card in a column, with a short note.
pub(crate) async fn move_card(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Result<Json<MoveBody>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    let Json(b) = body.map_err(ApiError::bad_request)?;
    let (me, staff) = actor(&st, &headers).await?;
    let (id, status) = (b.id, b.status.clone());
    run(&st, move |a| a.board_move(id, &b.status, &b.note, staff)).await?;
    staff_log(&me, &format!("moved card #{id} to {status}"));
    answer(&st, "Moved.", id, me.id, staff).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MergeBody {
    id: i64,
    into: i64,
}

/// `POST /api/board/merge`: staff fold a duplicate into another card; the answer is the card
/// kept.
pub(crate) async fn merge(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Result<Json<MergeBody>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    let Json(b) = body.map_err(ApiError::bad_request)?;
    let (me, staff) = actor(&st, &headers).await?;
    let (id, into) = (b.id, b.into);
    run(&st, move |a| a.board_merge(id, into, staff)).await?;
    staff_log(&me, &format!("merged card #{id} into #{into}"));
    answer(&st, &format!("Merged into #{into}."), into, me.id, staff).await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RemoveBody {
    id: i64,
}

/// `POST /api/board/remove`: staff take a card off the board (it is kept, marked removed).
pub(crate) async fn remove(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Result<Json<RemoveBody>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    let Json(b) = body.map_err(ApiError::bad_request)?;
    let (me, staff) = actor(&st, &headers).await?;
    let id = b.id;
    run(&st, move |a| a.board_remove(id, staff)).await?;
    staff_log(&me, &format!("removed card #{id}"));
    Ok(Json(json!({"message": "Removed."})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MilestonesBody {
    milestones: Vec<MilestoneIn>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct MilestoneIn {
    #[serde(default)]
    title: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    note: String,
}

/// `POST /api/board/milestones`: staff replace the milestone path.
pub(crate) async fn milestones(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Result<Json<MilestonesBody>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    let Json(b) = body.map_err(ApiError::bad_request)?;
    let (me, staff) = actor(&st, &headers).await?;
    if !staff {
        return Err(Error::StaffOnly.into());
    }
    let list: Vec<Milestone> = b
        .milestones
        .into_iter()
        .map(|m| Milestone {
            title: m.title,
            state: m.state,
            note: m.note,
        })
        .collect();
    let saved = run(&st, move |a| {
        a.board_save_milestones(&list, staff)?;
        a.board_milestones()
    })
    .await?;
    staff_log(&me, "saved the milestone path");
    Ok(Json(
        json!({"message": "Saved.", "milestones": milestones_json(&saved)}),
    ))
}
