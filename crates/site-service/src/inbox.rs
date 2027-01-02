//! The inbox over HTTP. The rules are in [`site_accounts::inbox`].
//!
//! - `GET /api/me/inbox`: how much is unread, the newest notes and the conversations.
//! - `GET /api/me/inbox/count[?after=<note id>]`: how much is unread, and the notes newer than a
//!   seen one, for the header's pop-ups.
//! - `POST /api/me/inbox/read {upto?}`: the notes are read, up to a note or all of them.
//! - `GET /api/me/messages?with=<name>[&as=<name>][&before=<id>]` or `?message=<id>[&before=]`:
//!   a page of one conversation, which marks it read.
//! - `POST /api/me/messages {to, as?, text}` sends a direct message.
//! - `GET /api/names?q=<prefix>`: held pilot names, for @mentions and a message's "To".
//!
//! Every route needs a session. Nothing about another account goes out but the pilot names it
//! wrote as and was written to as, never which other names share it.

use axum::Json;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use serde::Deserialize;
use serde_json::{Value, json};
use site_accounts::Error;
use site_accounts::inbox::{Conversation, Counts, Message, Note, Thread, ThreadBy};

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

fn counts_json(c: &Counts) -> Value {
    json!({
        "notes": c.notes,
        "messages": c.messages,
        "latest": c.latest,
        "latest_message": c.latest_message,
    })
}

fn note_json(n: &Note) -> Value {
    json!({
        "id": n.id,
        "kind": n.kind.as_str(),
        "to": n.to,
        "actor": n.actor,
        "actor_linked": n.actor_linked,
        "wall": n.wall,
        "thread": n.thread,
        "text": n.text,
        "created_at": n.created_at,
        "read": n.read,
    })
}

fn conversation_json(c: &Conversation) -> Value {
    json!({
        "id": c.id,
        "with": c.with,
        "as": c.as_name,
        "linked": c.linked,
        "last": c.last,
        "at": c.at,
        "from_me": c.from_me,
        "unread": c.unread,
    })
}

fn message_json(m: &Message) -> Value {
    json!({
        "id": m.id,
        "from": m.from,
        "to": m.to,
        "text": m.text,
        "created_at": m.created_at,
        "mine": m.mine,
    })
}

fn thread_json(t: &Thread) -> Value {
    json!({
        "with": t.with,
        "as": t.as_name,
        "linked": t.linked,
        "messages": t.messages.iter().map(message_json).collect::<Vec<_>>(),
        "more": t.more,
    })
}

/// `GET /api/me/inbox`: how much is unread, the newest notes and the conversations.
pub(crate) async fn inbox(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let me = session_account(&st, &headers).await?;
    take_all(&st, &[(Scope::InboxReads, &me.id.to_string())])?;
    let id = me.id;
    let i = run(&st, move |a| a.inbox(id)).await?;
    Ok(Json(json!({
        "counts": counts_json(&i.counts),
        "notes": i.notes.iter().map(note_json).collect::<Vec<_>>(),
        "conversations": i.conversations.iter().map(conversation_json).collect::<Vec<_>>(),
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CountQuery {
    #[serde(default)]
    after: Option<i64>,
}

/// `GET /api/me/inbox/count[?after=<latest seen>]`: how much is unread, and up to three unread
/// notes newer than what the header saw (0: nothing yet).
pub(crate) async fn count(
    State(st): State<AppState>,
    headers: HeaderMap,
    query: Result<Query<CountQuery>, QueryRejection>,
) -> ApiResult<Json<Value>> {
    let me = session_account(&st, &headers).await?;
    let Query(q) =
        query.map_err(|_| ApiError::bad_request_text("The count takes ?after=<note id>."))?;
    take_all(&st, &[(Scope::InboxReads, &me.id.to_string())])?;
    let id = me.id;
    let (c, fresh) = run(&st, move |a| a.inbox_counts(id, q.after)).await?;
    let mut out = counts_json(&c);
    out["fresh"] = fresh.iter().map(note_json).collect();
    Ok(Json(out))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReadBody {
    /// The newest note read; all of them when left out.
    #[serde(default)]
    upto: Option<i64>,
}

/// `POST /api/me/inbox/read {upto?}`: marks the notes read; how much is unread now. It counts
/// toward the same per-account limit as the inbox reads.
pub(crate) async fn read(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Result<Json<ReadBody>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    let me = session_account(&st, &headers).await?;
    let Json(b) = body.map_err(ApiError::bad_request)?;
    take_all(&st, &[(Scope::InboxReads, &me.id.to_string())])?;
    let id = me.id;
    let c = run(&st, move |a| a.mark_inbox_read(id, b.upto)).await?;
    Ok(Json(counts_json(&c)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ThreadQuery {
    #[serde(default)]
    with: Option<String>,
    #[serde(default, rename = "as")]
    as_name: Option<String>,
    #[serde(default)]
    message: Option<i64>,
    #[serde(default)]
    before: Option<i64>,
}

const THREAD_QUERY: &str = "A conversation takes ?with=<pilot name>[&as=<pilot name>] or ?message=<message id>, and \
     &before=<message id> for older messages.";

/// `GET /api/me/messages`: a page of one conversation, oldest first; reading it marks it read.
pub(crate) async fn thread(
    State(st): State<AppState>,
    headers: HeaderMap,
    query: Result<Query<ThreadQuery>, QueryRejection>,
) -> ApiResult<Json<Value>> {
    let me = session_account(&st, &headers).await?;
    let Query(q) = query.map_err(|_| ApiError::bad_request_text(THREAD_QUERY))?;
    let by = match (q.with, q.message) {
        (Some(w), None) => Ok((checked(&w)?, checked_as(q.as_name)?)),
        (None, Some(m)) if q.as_name.is_none() => Err(m),
        _ => return Err(ApiError::bad_request_text(THREAD_QUERY)),
    };
    let (id, before) = (me.id, q.before);
    let t = run(&st, move |a| match &by {
        Ok((name, as_name)) => a.thread(
            id,
            ThreadBy::With {
                name,
                as_name: as_name.as_deref(),
            },
            before,
        ),
        Err(m) => a.thread(id, ThreadBy::Message(*m), before),
    })
    .await?;
    Ok(Json(thread_json(&t)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SendBody {
    to: String,
    /// Which of the account's pilot names to write as.
    #[serde(default, rename = "as")]
    as_name: Option<String>,
    text: String,
}

/// `POST /api/me/messages {to, as?, text}`: sends a direct message.
pub(crate) async fn send(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Result<Json<SendBody>, JsonRejection>,
) -> ApiResult<Json<Value>> {
    let me = session_account(&st, &headers).await?;
    let Json(b) = body.map_err(ApiError::bad_request)?;
    let to = checked(&b.to)?;
    let as_name = checked_as(b.as_name)?;
    let id = me.id;
    let m = run(&st, move |a| {
        a.send_message(id, &to, as_name.as_deref(), &b.text)
    })
    .await?;
    Ok(Json(json!({
        "message": format!("Sent to {}.", m.to),
        "sent": message_json(&m),
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NamesQuery {
    #[serde(default)]
    q: String,
}

/// `GET /api/names?q=<prefix>`: up to eight held pilot names starting with a prefix of two or
/// more characters, any case.
pub(crate) async fn names(
    State(st): State<AppState>,
    headers: HeaderMap,
    query: Result<Query<NamesQuery>, QueryRejection>,
) -> ApiResult<Json<Value>> {
    let me = session_account(&st, &headers).await?;
    let Query(q) = query
        .map_err(|_| ApiError::bad_request_text("Name lookup takes ?q=<the name's start>."))?;
    take_all(&st, &[(Scope::NameLookups, &me.id.to_string())])?;
    let list = run(&st, move |a| a.search_names(&q.q)).await?;
    Ok(Json(json!({ "names": list })))
}
