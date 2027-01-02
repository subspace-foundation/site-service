//! The SubSpace Foundation site service: the JSON API behind the Hub.
//!
//! This first slice serves Foundation accounts under `/api/` (see `docs/api.md`). The service
//! listens on loopback behind a reverse proxy that terminates TLS and serves the static site on
//! the same origin, so the API needs no CORS and the session cookie can be `__Host-` prefixed.

pub mod admin;
mod armory;
mod armory_slots;
mod board;
pub mod config;
pub mod features;
mod foundry;
mod friends;
mod inbox;
mod link;
pub mod mailers;
pub mod names;
mod profiles;
pub mod ratelimit;
pub mod sheets;
mod shiplab;
pub mod uploads;

use std::convert::Infallible;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;

use axum::extract::rejection::JsonRejection;
use axum::extract::{ConnectInfo, DefaultBodyLimit, FromRequestParts, Path, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post, put};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;

use ratelimit::{RateLimiter, RetryAfter, Scope};
use site_accounts::{Account, Accounts, Clock, Error, GamePass, Session, rules};

/// Largest request body accepted, in bytes. Every request is a few short fields.
pub const BODY_LIMIT: usize = 16 * 1024;
/// Largest body of a relayed zone op, in bytes: an owner script's source is up to 64 KiB of
/// UTF-8 (zone-link 0.27.0), which JSON may double with escapes, and a full timer list
/// (0.32.0) passes 16 KiB too.
pub const OPS_BODY_LIMIT: usize = 192 * 1024;
/// How long the ops route waits for a request's body. It reads the body only after checking the
/// session, as the upload routes do, so only a signed-in account can send one, and a slow one
/// holds a connection's [`OPS_BODY_LIMIT`] for no longer than this.
pub const OPS_BODY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// What the handlers share.
#[derive(Clone)]
pub struct AppState(Arc<Inner>);

struct Inner {
    accounts: Accounts,
    limits: RateLimiter,
    clock: Arc<dyn Clock>,
    origin: String,
    trust_proxy: bool,
    cookie_secure: bool,
    link: Option<Arc<site_link::Link>>,
    catalogue: Option<Arc<features::Catalogue>>,
    admins: Arc<admin::Admins>,
    /// The folder of admin pages (`SITE_ADMIN_PAGES`), if any.
    admin_pages: Option<std::path::PathBuf>,
    /// Owner uploads (`SITE_UPLOADS`), if the site takes them.
    uploads: Option<Arc<uploads::Uploads>>,
    shiplab: Option<shiplab::Worker>,
}

impl AppState {
    /// Builds the state. `origin` is the site's public origin (`https://example.org`).
    pub fn new(
        accounts: Accounts,
        limits: RateLimiter,
        clock: Arc<dyn Clock>,
        origin: &str,
        trust_proxy: bool,
        cookie_secure: bool,
    ) -> Self {
        Self(Arc::new(Inner {
            accounts,
            limits,
            clock,
            origin: origin.trim_end_matches('/').to_owned(),
            trust_proxy,
            cookie_secure,
            link: None,
            catalogue: None,
            admins: Arc::new(admin::Admins::none()),
            admin_pages: None,
            uploads: None,
            shiplab: std::env::var("SITE_SHIPLAB_WORKER_URL")
                .ok()
                .and_then(shiplab::http_worker),
        }))
    }

    /// Uses `admins` for the admin role (`/api/me`'s `admin`, the admin pages). Call before the
    /// state is shared.
    pub fn with_admins(self, admins: Arc<admin::Admins>) -> Self {
        let Ok(mut inner) = Arc::try_unwrap(self.0) else {
            panic!("AppState::with_admins is called before the state is cloned");
        };
        inner.admins = admins;
        Self(Arc::new(inner))
    }

    /// Serves the admin pages in `dir` to admins. Call before the state is shared.
    pub fn with_admin_pages(self, dir: std::path::PathBuf) -> Self {
        let Ok(mut inner) = Arc::try_unwrap(self.0) else {
            panic!("AppState::with_admin_pages is called before the state is cloned");
        };
        inner.admin_pages = Some(dir);
        Self(Arc::new(inner))
    }

    /// Takes owner uploads into `uploads`. Call before the state is shared.
    pub fn with_uploads(self, uploads: Arc<uploads::Uploads>) -> Self {
        let Ok(mut inner) = Arc::try_unwrap(self.0) else {
            panic!("AppState::with_uploads is called before the state is cloned");
        };
        inner.uploads = Some(uploads);
        Self(Arc::new(inner))
    }

    /// Owner uploads, if the site takes them (for housekeeping).
    pub fn uploads(&self) -> Option<Arc<uploads::Uploads>> {
        self.0.uploads.clone()
    }

    /// The admins (to reload them).
    pub fn admins(&self) -> Arc<admin::Admins> {
        self.0.admins.clone()
    }

    /// Turns on the zone link (`/link/v1` and the zone routes under `/api/me/`). Call before the
    /// state is shared.
    pub fn with_link(self, link: Arc<site_link::Link>) -> Self {
        let Ok(mut inner) = Arc::try_unwrap(self.0) else {
            panic!("AppState::with_link is called before the state is cloned");
        };
        inner.link = Some(link);
        Self(Arc::new(inner))
    }

    /// Uses the Hub's feature catalogue: the only bundles the site relays feature ops for. Call
    /// before the state is shared.
    pub fn with_catalogue(self, catalogue: Arc<features::Catalogue>) -> Self {
        let Ok(mut inner) = Arc::try_unwrap(self.0) else {
            panic!("AppState::with_catalogue is called before the state is cloned");
        };
        inner.catalogue = Some(catalogue);
        Self(Arc::new(inner))
    }

    /// The feature catalogue, if the site has one.
    pub fn catalogue(&self) -> Option<Arc<features::Catalogue>> {
        self.0.catalogue.clone()
    }

    /// The zone link, if it is on.
    pub fn link(&self) -> Option<Arc<site_link::Link>> {
        self.0.link.clone()
    }

    /// The account service (for housekeeping).
    pub fn accounts(&self) -> &Accounts {
        &self.0.accounts
    }

    fn cookie_name(&self) -> &'static str {
        if self.0.cookie_secure {
            "__Host-fsid"
        } else {
            "fsid"
        }
    }
}

/// The HTTP routes.
pub fn router(state: AppState) -> Router {
    let lab = if state.0.shiplab.is_some() {
        Router::new()
            .route("/api/shiplab/status", get(shiplab::status))
            .route("/api/me/shiplab/jobs", post(shiplab::create))
            .route("/api/me/shiplab/jobs/{id}", get(shiplab::get))
            .route("/api/me/shiplab/jobs/{id}/keep", post(shiplab::keep))
    } else {
        Router::new()
    };
    Router::new()
        .merge(lab)
        .route("/api/health", get(health))
        .route("/api/accounts", post(sign_up))
        .route("/api/accounts/verify", post(verify))
        .route("/api/accounts/verify/resend", post(resend))
        .route("/api/sessions", post(sign_in))
        .route("/api/sessions/current", delete(sign_out))
        .route("/api/me", get(me))
        .route("/api/admin/pages/{page}", get(admin_page))
        .route("/api/me/names", post(add_name))
        .route("/api/me/names/{name}", delete(release_name))
        .route("/api/me/password", post(change_password))
        .route("/api/me/email", post(add_email))
        .route("/api/me/game-pass", post(game_pass))
        .route("/api/me/link-codes", post(link::new_code))
        .route("/api/me/zones", get(link::zones))
        .route("/api/me/zones/{zone_id}", delete(link::revoke))
        .route(
            "/api/me/zones/{zone_id}/ops",
            // The handler reads its own body, after the session, up to OPS_BODY_LIMIT.
            post(link::op),
        )
        .route("/api/me/zones/{zone_id}/rights", get(link::rights))
        .route(
            "/api/me/zones/{zone_id}/catalogue",
            get(link::catalogue_for_zone),
        )
        .route("/api/me/bindings/{binding}", delete(link::unbind))
        .route("/api/arenas", get(link::arena_directory))
        .route("/api/zones/{zone_id}/arenas", get(link::public_arenas))
        .route(
            "/api/zones/{zone_id}/arena-log",
            get(link::public_arena_log),
        )
        .route(
            "/api/me/uploads",
            post(uploads::upload)
                .layer(DefaultBodyLimit::max(uploads::UPLOAD_MAX))
                .get(uploads::list),
        )
        .route("/api/me/uploads/{name}", delete(uploads::remove))
        .route("/api/me/armory", get(armory::list).post(armory::save))
        .route(
            "/api/me/armory/files",
            post(armory::upload_file).layer(DefaultBodyLimit::max(sheets::FILE_MAX)),
        )
        .route(
            "/api/me/armory/{id}",
            get(armory::read)
                .put(armory::replace)
                .patch(armory::rename)
                .delete(armory::remove),
        )
        .route("/api/me/armory/{id}/file", get(armory::file))
        .route(
            "/api/me/armory/slots",
            get(armory_slots::slots).put(armory_slots::put_slot),
        )
        .route(
            "/api/me/armory/sets",
            get(armory_slots::sets).post(armory_slots::new_set),
        )
        .route(
            "/api/me/armory/sets/{id}",
            patch(armory_slots::rename_set).delete(armory_slots::remove_set),
        )
        .route(
            "/api/me/armory/sets/{id}/items",
            put(armory_slots::put_item),
        )
        .route("/api/me/armory/sets/{id}/apply", post(armory_slots::apply))
        .route("/api/me/armory/{id}/cells", put(armory_slots::put_cells))
        .route("/api/me/armory/{id}/wear", post(armory_slots::wear))
        .route("/api/me/armory/{id}/off", post(armory_slots::off))
        .route(
            "/api/me/armory/{id}/share",
            post(foundry::share).delete(foundry::unshare),
        )
        .route("/api/foundry", get(foundry::list))
        .route("/api/foundry/pilots", get(foundry::pilots))
        .route("/api/foundry/{fid}", get(foundry::view))
        .route("/api/foundry/{fid}/file", get(foundry::file))
        .route("/api/foundry/{fid}/keep", post(foundry::keep))
        .route("/api/foundry/{fid}/report", post(foundry::report))
        .route("/api/admin/foundry/reports", get(foundry::reports))
        .route(
            "/api/admin/foundry/reports/{rid}/dismiss",
            post(foundry::dismiss),
        )
        .route("/api/admin/foundry/{fid}/takedown", post(foundry::takedown))
        .route("/api/board", get(board::get_board).post(board::suggest))
        .route("/api/board/vote", post(board::vote))
        .route("/api/board/edit", post(board::edit))
        .route("/api/board/move", post(board::move_card))
        .route("/api/board/merge", post(board::merge))
        .route("/api/board/remove", post(board::remove))
        .route("/api/board/milestones", post(board::milestones))
        .route("/api/profiles/{name}", get(profiles::get_profile))
        .route("/api/profiles/{name}/avatar", get(profiles::avatar))
        .route(
            "/api/profiles/{name}/wall",
            get(profiles::get_wall).post(profiles::post_wall),
        )
        .route(
            "/api/profiles/{name}/wall/{id}",
            delete(profiles::remove_wall_post),
        )
        .route("/api/me/profile", post(profiles::save_profile))
        .route("/api/admin/profiles/{name}", post(profiles::moderate))
        .route("/api/me/friends", get(friends::list).post(friends::add))
        .route("/api/me/friends/{name}", delete(friends::remove))
        .route("/api/me/inbox", get(inbox::inbox))
        .route("/api/me/inbox/count", get(inbox::count))
        .route("/api/me/inbox/read", post(inbox::read))
        .route("/api/me/messages", get(inbox::thread).post(inbox::send))
        .route("/api/names", get(inbox::names))
        .route("/u/{name}", get(uploads::serve))
        .route("/a/{name}", get(uploads::serve_armory))
        .route("/link/v1", get(link::zone_socket))
        .route("/api/password/forgot", post(forgot))
        .route("/api/password/reset", post(reset))
        .fallback(not_found)
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .layer(middleware::from_fn_with_state(state.clone(), guard))
        .with_state(state)
}

// --- errors -----------------------------------------------------------------------------------

/// An error answer: `{"error": {"code", "message"}}` with a fitting status.
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
    retry_after: Option<u64>,
    /// For `zone_error`: the code the zone answered with.
    zone_code: Option<String>,
    /// For `zone_error` from a feature op: the other members of the zone's error (`stage`,
    /// `rolled_back`, `unmet`, ...).
    zone_detail: Option<serde_json::Map<String, serde_json::Value>>,
}

impl ApiError {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            retry_after: None,
            zone_code: None,
            zone_detail: None,
        }
    }

    fn internal() -> Self {
        Error::Internal.into()
    }

    fn bad_request(e: JsonRejection) -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            "bad_request",
            format!("The request could not be read: {}", e.body_text()),
        )
    }

    fn bad_request_text(text: &str) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "bad_request", text.to_owned())
    }
}

impl From<Error> for ApiError {
    fn from(e: Error) -> Self {
        let status = match e {
            Error::InvalidName(_) | Error::InvalidEmail | Error::InvalidPassword(_) => {
                StatusCode::UNPROCESSABLE_ENTITY
            }
            Error::NameTaken | Error::NameLimit | Error::LastName | Error::EmailSet => {
                StatusCode::CONFLICT
            }
            Error::NotYourName => StatusCode::NOT_FOUND,
            Error::WrongCredentials | Error::NotSignedIn => StatusCode::UNAUTHORIZED,
            Error::EmailNotVerified => StatusCode::FORBIDDEN,
            Error::InvalidToken => StatusCode::BAD_REQUEST,
            Error::UploadLimit(site_accounts::UploadLimit::PerDay) => StatusCode::TOO_MANY_REQUESTS,
            Error::UploadLimit(site_accounts::UploadLimit::Storage) => StatusCode::CONFLICT,
            Error::UploadLimit(site_accounts::UploadLimit::Site) => {
                StatusCode::INSUFFICIENT_STORAGE
            }
            Error::NoSuchUpload
            | Error::NoSuchItem
            | Error::NoSuchSet
            | Error::NotShared
            | Error::NoSuchReport => StatusCode::NOT_FOUND,
            Error::InvalidItem(_) | Error::InvalidReport(_) => StatusCode::UNPROCESSABLE_ENTITY,
            Error::ArmoryFull
            | Error::OwnItem
            | Error::AlreadyKept
            | Error::TakenDown
            | Error::SharedFull
            | Error::ProviderTerms(_)
            | Error::AlreadyReported => StatusCode::CONFLICT,
            Error::ShareDaily => StatusCode::TOO_MANY_REQUESTS,
            Error::InvalidCard(_) => StatusCode::UNPROCESSABLE_ENTITY,
            Error::NoSuchCard(_) => StatusCode::NOT_FOUND,
            Error::VotingClosed => StatusCode::CONFLICT,
            Error::NotCardAuthor(_) | Error::StaffOnly => StatusCode::FORBIDDEN,
            Error::SuggestLimit(_) => StatusCode::TOO_MANY_REQUESTS,
            Error::NoSuchPilot | Error::NoSuchPost => StatusCode::NOT_FOUND,
            Error::InvalidProfile(_) | Error::InvalidPost(_) => StatusCode::UNPROCESSABLE_ENTITY,
            Error::NotPostRemover => StatusCode::FORBIDDEN,
            Error::WallLimit(_) => StatusCode::TOO_MANY_REQUESTS,
            Error::OwnName | Error::AsRequired(_) => StatusCode::UNPROCESSABLE_ENTITY,
            Error::NotFriends => StatusCode::NOT_FOUND,
            Error::FriendLimit(_) | Error::RequestLimit(_) => StatusCode::CONFLICT,
            Error::InvalidMessage(_) => StatusCode::UNPROCESSABLE_ENTITY,
            Error::MessageLimit(_) => StatusCode::TOO_MANY_REQUESTS,
            Error::NoSuchConversation => StatusCode::NOT_FOUND,
            Error::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        };
        let mut out = Self::new(status, e.code(), e.to_string());
        if let Error::UploadLimit(l) = e {
            let mut d = serde_json::Map::new();
            d.insert("limit".into(), l.name().into());
            out.zone_detail = Some(d);
        }
        out
    }
}

impl From<RetryAfter> for ApiError {
    fn from(r: RetryAfter) -> Self {
        let minutes = r.0.div_ceil(60);
        let mut e = Self::new(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            format!(
                "Too many tries. Try again in {minutes} minute{}.",
                if minutes == 1 { "" } else { "s" }
            ),
        );
        e.retry_after = Some(r.0);
        e
    }
}

impl ApiError {
    /// The `error` object of the answer.
    fn body(&self) -> serde_json::Value {
        let mut error = json!({"code": self.code, "message": self.message});
        if let Some(z) = &self.zone_code {
            error["zone_code"] = json!(z);
        }
        if let Some(d) = &self.zone_detail
            && !d.is_empty()
        {
            error["detail"] = json!(d);
        }
        error
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let error = self.body();
        let mut res = (self.status, Json(json!({ "error": error }))).into_response();
        if let Some(s) = self.retry_after {
            res.headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(s));
        }
        res
    }
}

type ApiResult<T> = Result<T, ApiError>;

// --- plumbing ---------------------------------------------------------------------------------

/// Runs an account call on a blocking thread (it hashes passwords and uses SQLite).
async fn run<T: Send + 'static>(
    st: &AppState,
    f: impl FnOnce(&Accounts) -> Result<T, Error> + Send + 'static,
) -> ApiResult<T> {
    let inner = st.0.clone();
    tokio::task::spawn_blocking(move || f(&inner.accounts))
        .await
        .map_err(|e| {
            tracing::error!(target: "api", "an account call panicked: {e}");
            ApiError::internal()
        })?
        .map_err(ApiError::from)
}

/// Checks every bucket first, then takes from all of them, so one refusal costs nothing.
fn take_all(st: &AppState, keys: &[(Scope, &str)]) -> ApiResult<()> {
    for (scope, key) in keys {
        st.0.limits.check(*scope, key)?;
    }
    for (scope, key) in keys {
        st.0.limits.take(*scope, key)?;
    }
    Ok(())
}

/// The client's address: the connection's peer, or (behind a trusted proxy on the same host) the
/// last `X-Forwarded-For` entry, which is the one that proxy wrote.
pub struct ClientIp(pub IpAddr);

impl FromRequestParts<AppState> for ClientIp {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, Infallible> {
        let peer = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|c| c.0.ip());
        let forwarded = || {
            parts
                .headers
                .get_all("x-forwarded-for")
                .iter()
                .next_back()?
                .to_str()
                .ok()?
                .rsplit(',')
                .next()?
                .trim()
                .parse::<IpAddr>()
                .ok()
        };
        let ip = if st.0.trust_proxy {
            forwarded().or(peer)
        } else {
            peer
        };
        Ok(ClientIp(ip.unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED))))
    }
}

impl ClientIp {
    fn key(&self) -> String {
        ratelimit::ip_key(self.0)
    }
}

fn session_token(st: &AppState, headers: &HeaderMap) -> Option<String> {
    let name = st.cookie_name();
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| v.to_owned())
        .filter(|v| !v.is_empty())
}

fn require_session(st: &AppState, headers: &HeaderMap) -> ApiResult<String> {
    session_token(st, headers).ok_or_else(|| Error::NotSignedIn.into())
}

fn cookie(st: &AppState, value: &str, max_age: i64) -> HeaderValue {
    let secure = if st.0.cookie_secure { "; Secure" } else { "" };
    let c = format!(
        "{}={value}; Path=/; HttpOnly; SameSite=Lax; Max-Age={}{secure}",
        st.cookie_name(),
        max_age.max(0)
    );
    HeaderValue::from_str(&c).expect("cookie header is ASCII")
}

#[derive(Serialize)]
struct SessionBody {
    account: Account,
    expires_at: i64,
}

fn signed_in(st: &AppState, s: Session) -> Response {
    let max_age = s.expires_at - st.0.clock.now();
    let mut res = Json(SessionBody {
        account: s.account,
        expires_at: s.expires_at,
    })
    .into_response();
    res.headers_mut()
        .insert(header::SET_COOKIE, cookie(st, &s.token, max_age));
    res
}

fn accepted() -> Response {
    (StatusCode::ACCEPTED, Json(json!({"status": "check_email"}))).into_response()
}

/// Refuses state-changing requests from other sites, and marks every answer uncacheable unless
/// its handler chose otherwise (only the public arena directory does, for its public pages).
async fn guard(State(st): State<AppState>, req: Request, next: Next) -> Response {
    if !matches!(*req.method(), Method::GET | Method::HEAD | Method::OPTIONS) {
        let h = req.headers();
        let cross = match h.get(header::ORIGIN) {
            Some(o) => o.as_bytes() != st.0.origin.as_bytes(),
            None => h.get("sec-fetch-site").is_some_and(|v| v == "cross-site"),
        };
        if cross {
            return ApiError::new(
                StatusCode::FORBIDDEN,
                "bad_origin",
                "This request came from another site.",
            )
            .into_response();
        }
    }
    let mut res = next.run(req).await;
    let h = res.headers_mut();
    h.entry(header::CACHE_CONTROL)
        .or_insert(HeaderValue::from_static("no-store"));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    res
}

async fn not_found() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "not_found", "There is nothing here.")
}

// --- handlers ---------------------------------------------------------------------------------

async fn health() -> Json<serde_json::Value> {
    Json(json!({"ok": true, "version": env!("CARGO_PKG_VERSION")}))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SignUpBody {
    name: String,
    /// Absent or `null`: an account without an address, active (and signed in) at once.
    #[serde(default)]
    email: Option<String>,
    password: String,
}

async fn sign_up(
    State(st): State<AppState>,
    ip: ClientIp,
    body: Result<Json<SignUpBody>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(b) = body.map_err(ApiError::bad_request)?;
    let ip = ip.key();
    let Some(email) = b.email else {
        // No address: only the name can be taken, and names are public. Counts like any sign-up
        // that goes through.
        st.0.limits.check(Scope::SignUpIp, &ip)?;
        let s = run(&st, move |a| a.sign_up_without_email(&b.name, &b.password)).await?;
        take_all(&st, &[(Scope::SignUpIp, &ip)]).ok();
        return Ok(signed_in(&st, s));
    };
    let email_key = rules::email_key(email.trim());
    // Only sign-ups that go through (and send an email) count, so a typo costs nothing.
    let keys = [
        (Scope::SignUpIp, ip.as_str()),
        (Scope::MailAddress, email_key.as_str()),
    ];
    for (scope, key) in &keys {
        st.0.limits.check(*scope, key)?;
    }
    run(&st, move |a| a.sign_up(&b.name, &email, &b.password)).await?;
    take_all(&st, &keys).ok(); // checked above; a race may let one extra through
    Ok(accepted())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TokenBody {
    token: String,
}

async fn verify(
    State(st): State<AppState>,
    ip: ClientIp,
    body: Result<Json<TokenBody>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(b) = body.map_err(ApiError::bad_request)?;
    take_all(&st, &[(Scope::TokenIp, &ip.key())])?;
    let s = run(&st, move |a| a.verify_email(&b.token)).await?;
    Ok(signed_in(&st, s))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EmailBody {
    email: String,
}

async fn mail_request(
    st: AppState,
    ip: ClientIp,
    body: Result<Json<EmailBody>, JsonRejection>,
    f: fn(&Accounts, &str) -> Result<(), Error>,
) -> ApiResult<Response> {
    let Json(b) = body.map_err(ApiError::bad_request)?;
    email_request(st, ip, b.email, f).await
}

/// Mails the owner of an address ("resend the link", "forgot password"), limited per client
/// address and per email address.
async fn email_request(
    st: AppState,
    ip: ClientIp,
    email: String,
    f: fn(&Accounts, &str) -> Result<(), Error>,
) -> ApiResult<Response> {
    let email = rules::email(&email)?;
    let key = rules::email_key(&email);
    take_all(
        &st,
        &[(Scope::MailIp, &ip.key()), (Scope::MailAddress, &key)],
    )?;
    run(&st, move |a| f(a, &email)).await?;
    Ok(accepted())
}

async fn resend(
    State(st): State<AppState>,
    ip: ClientIp,
    body: Result<Json<EmailBody>, JsonRejection>,
) -> ApiResult<Response> {
    mail_request(st, ip, body, Accounts::resend_verification).await
}

/// `{login}` (a pilot name, or an email address if it holds an `@`) or, from older pages,
/// `{email}`. Exactly one of the two.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ForgotBody {
    login: Option<String>,
    email: Option<String>,
}

async fn forgot(
    State(st): State<AppState>,
    ip: ClientIp,
    body: Result<Json<ForgotBody>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(b) = body.map_err(ApiError::bad_request)?;
    let login = match (b.login, b.email) {
        (Some(login), None) => login,
        (None, Some(email)) => {
            return email_request(st, ip, email, Accounts::forgot_password).await;
        }
        _ => {
            return Err(ApiError::bad_request_text(
                "Send either a login (a pilot name or an email address) or an email.",
            ));
        }
    };
    if login.contains('@') {
        return email_request(st, ip, login, Accounts::forgot_password).await;
    }
    // A pilot name: limited per name as well as per client address. The account's own address is
    // not used as a key, since a limit that trips for a name because of its email would say which
    // name the address holds.
    let key = rules::forgot_login_key(&login)?;
    take_all(&st, &[(Scope::MailIp, &ip.key()), (Scope::MailName, &key)])?;
    run(&st, move |a| a.forgot_password_for_login(&login)).await?;
    Ok(accepted())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SignInBody {
    login: String,
    password: String,
}

async fn sign_in(
    State(st): State<AppState>,
    ip: ClientIp,
    body: Result<Json<SignInBody>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(b) = body.map_err(ApiError::bad_request)?;
    let ip = ip.key();
    // Failures count per account and client address: every login of one account (its names, its
    // email) shares the bucket, and a stranger failing on purpose fills only their own.
    let login = b.login.clone();
    let key = match run(&st, move |a| a.account_id_for_login(&login)).await? {
        Some(id) => format!("account {id} from {ip}"),
        None => format!("login {} from {ip}", b.login.trim().to_lowercase()),
    };
    st.0.limits.check(Scope::SignInAccount, &key)?;
    take_all(&st, &[(Scope::SignInIp, &ip)])?;
    match run(&st, move |a| a.sign_in(&b.login, &b.password)).await {
        Ok(s) => Ok(signed_in(&st, s)),
        Err(e) => {
            if e.code == Error::WrongCredentials.code() {
                let _ = st.0.limits.take(Scope::SignInAccount, &key);
            }
            Err(e)
        }
    }
}

async fn sign_out(State(st): State<AppState>, headers: HeaderMap) -> ApiResult<Response> {
    if let Some(t) = session_token(&st, &headers) {
        run(&st, move |a| a.sign_out(&t)).await?;
    }
    let mut res = StatusCode::NO_CONTENT.into_response();
    res.headers_mut()
        .insert(header::SET_COOKIE, cookie(&st, "", 0));
    Ok(res)
}

/// `/api/me`: the account, and whether it is an admin.
#[derive(Serialize)]
struct Me {
    #[serde(flatten)]
    account: Account,
    admin: bool,
}

async fn me(State(st): State<AppState>, headers: HeaderMap) -> ApiResult<Json<Me>> {
    let t = require_session(&st, &headers)?;
    let account = run(&st, move |a| a.account_for_session(&t)).await?;
    let admin = st.0.admins.is_admin(&account);
    Ok(Json(Me { account, admin }))
}

/// `GET /api/admin/pages/{page}`: an admin page, to a signed-in admin. Anyone else gets the
/// plain 404 any missing path gets, so the page's existence is not revealed.
async fn admin_page(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(page): Path<String>,
) -> Response {
    let account = match session_token(&st, &headers) {
        Some(t) => run(&st, move |a| a.account_for_session(&t)).await.ok(),
        None => None,
    };
    // The page comes from the URL, decoded, so it is logged with Debug (quoted, control
    // characters escaped): a `%0A` in it cannot start a forged log line.
    let page_log = page.chars().take(64).collect::<String>();
    let Some(account) = account.as_ref().filter(|a| st.0.admins.is_admin(a)) else {
        match &account {
            Some(a) => {
                tracing::info!(target: "admin", account = a.id, page = ?page_log, "admin page refused: not an admin")
            }
            // Anyone can send these, so they stay out of the normal log.
            None => {
                tracing::debug!(target: "admin", page = ?page_log, "admin page refused: not signed in")
            }
        }
        return not_found().await.into_response();
    };
    let text = match &st.0.admin_pages {
        Some(dir) => {
            let (dir, p) = (dir.clone(), page.clone());
            tokio::task::spawn_blocking(move || admin::page(&dir, &p))
                .await
                .ok()
                .flatten()
        }
        None => None,
    };
    tracing::info!(target: "admin", account = account.id, page = ?page_log, served = text.is_some(), "admin page");
    match text {
        Some(t) => (
            [
                (header::CONTENT_TYPE, "text/html; charset=utf-8"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            t,
        )
            .into_response(),
        None => not_found().await.into_response(),
    }
}

/// The signed-in account (no rate limit taken).
async fn session_account(st: &AppState, headers: &HeaderMap) -> ApiResult<Account> {
    let t = require_session(st, headers)?;
    run(st, move |a| a.account_for_session(&t)).await
}

/// Resolves the session and takes from the account's bucket.
async fn signed_in_account(st: &AppState, headers: &HeaderMap) -> ApiResult<String> {
    let t = require_session(st, headers)?;
    let t2 = t.clone();
    let acct = run(st, move |a| a.account_for_session(&t2)).await?;
    take_all(st, &[(Scope::Account, &acct.id.to_string())])?;
    Ok(t)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddEmailBody {
    email: String,
    current: String,
}

/// Adds a recovery address to an account made without one. Limited per account, per client
/// address and per email address, like every request that sends an email.
async fn add_email(
    State(st): State<AppState>,
    ip: ClientIp,
    headers: HeaderMap,
    body: Result<Json<AddEmailBody>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(b) = body.map_err(ApiError::bad_request)?;
    let email = rules::email(&b.email)?;
    let key = rules::email_key(&email);
    let t = signed_in_account(&st, &headers).await?;
    take_all(
        &st,
        &[(Scope::MailIp, &ip.key()), (Scope::MailAddress, &key)],
    )?;
    run(&st, move |a| a.add_email(&t, &email, &b.current)).await?;
    Ok(accepted())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NameBody {
    name: String,
}

async fn add_name(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Result<Json<NameBody>, JsonRejection>,
) -> ApiResult<Json<Account>> {
    let Json(b) = body.map_err(ApiError::bad_request)?;
    let t = signed_in_account(&st, &headers).await?;
    Ok(Json(run(&st, move |a| a.add_name(&t, &b.name)).await?))
}

async fn release_name(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> ApiResult<Json<Account>> {
    let t = signed_in_account(&st, &headers).await?;
    Ok(Json(run(&st, move |a| a.release_name(&t, &name)).await?))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChangePasswordBody {
    current: String,
    new: String,
}

async fn change_password(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Result<Json<ChangePasswordBody>, JsonRejection>,
) -> ApiResult<StatusCode> {
    let Json(b) = body.map_err(ApiError::bad_request)?;
    let t = signed_in_account(&st, &headers).await?;
    run(&st, move |a| a.change_password(&t, &b.current, &b.new)).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResetBody {
    token: String,
    password: String,
}

async fn reset(
    State(st): State<AppState>,
    ip: ClientIp,
    body: Result<Json<ResetBody>, JsonRejection>,
) -> ApiResult<Response> {
    let Json(b) = body.map_err(ApiError::bad_request)?;
    take_all(&st, &[(Scope::TokenIp, &ip.key())])?;
    let s = run(&st, move |a| a.reset_password(&b.token, &b.password)).await?;
    Ok(signed_in(&st, s))
}

/// A single-use pass for one of the signed-in account's pilot names, which the browser client
/// logs in to a zone with in place of the password (zones on the central biller only).
async fn game_pass(
    State(st): State<AppState>,
    headers: HeaderMap,
    body: Result<Json<NameBody>, JsonRejection>,
) -> ApiResult<Json<GamePass>> {
    let Json(b) = body.map_err(ApiError::bad_request)?;
    let t = signed_in_account(&st, &headers).await?;
    Ok(Json(run(&st, move |a| a.game_pass(&t, &b.name)).await?))
}
