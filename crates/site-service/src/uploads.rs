//! Owner uploads: a map, level file or cosmetic pack an arena's owner puts on the site so their
//! zone can fetch it (zone-link 0.4.0 owner writes take a URL).
//!
//! What owners upload is untrusted. So:
//!
//! - only a signed-in account uploads, from the site's own pages, within limits per kind, per day,
//!   in storage and in rate;
//! - each file is checked for its kind before it is kept (the zone checks it again, fully);
//! - it is kept under a random name that says nothing about the account, in a folder of its own;
//! - it is served only as a download: `application/octet-stream`, `attachment`, `nosniff` and a
//!   sandbox policy, from a host other than the site's (`SITE_UPLOADS_URL`), never as a page;
//! - uploads older than [`KEEP_DAYS`] are removed, and so are files no account holds.
//!
//! Armory files (maps, tilesets, graphics and banners an account keeps, [`crate::sheets`]) live
//! in the folder's own `armory/`, are served the same way under `/a/`, and are kept while an
//! item or a shared snapshot names them: the 30-day tidy leaves them alone.

use std::io::Write;
use std::path::{Path as FsPath, PathBuf};

use axum::Json;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use site_accounts::{Upload, UploadLimits};

use crate::ratelimit::Scope;
use crate::{ApiError, ApiResult, AppState, run, session_account, take_all};

/// The most a map may be (zone-link 0.4.0 `MapMaxBytes` default).
pub const MAP_MAX: usize = 2 * 1024 * 1024;
/// The most a level file may be (`FileMaxBytes` default).
pub const FILE_MAX: usize = 5 * 1024 * 1024;
/// The most a cosmetic pack may be.
pub const PACK_MAX: usize = 5 * 1024 * 1024;
/// The largest upload of any kind: the body limit of the upload route.
pub const UPLOAD_MAX: usize = FILE_MAX;
/// Uploads one account may make in any 24 hours.
pub const PER_DAY: i64 = 30;
/// Bytes all of one account's uploads may hold.
pub const STORAGE: i64 = 40 * 1024 * 1024;
/// Days an upload is kept. A zone keeps its own copy once it has fetched one.
pub const KEEP_DAYS: i64 = 30;
/// The most the unpacked sections of a level file may add up to (zone-link 0.4.0).
const LVZ_UNPACKED_MAX: u64 = 16 * 1024 * 1024;

/// The most all uploads together hold unless `SITE_UPLOADS_MAX` says otherwise: 2 GiB.
pub const SITE_MAX: i64 = 2 * 1024 * 1024 * 1024;
/// The disk the uploads are on keeps at least this free: an upload that would leave less is
/// refused (where the system says how much is free; on Unix).
pub const FREE_FLOOR: u64 = 1024 * 1024 * 1024;

/// Where uploads are kept and where they are served from.
#[derive(Debug, Clone)]
pub struct Uploads {
    dir: PathBuf,
    /// The public base the names go after, like `https://files.example.org/u`.
    base: String,
    /// The base's host (and port, if it says one), in lower case: the only `Host` `/u/` answers.
    host: String,
    /// The public base Armory files go after: the base with `/a` for its last part.
    armory_base: String,
    /// The most all uploads together may hold.
    max: i64,
}

impl Uploads {
    /// Keeps uploads in `dir` (made if missing), served under `base`, at most `max` bytes of
    /// them in all.
    pub fn new(dir: PathBuf, base: &str, max: i64) -> Result<Self, String> {
        std::fs::create_dir_all(dir.join(ARMORY_DIR))
            .map_err(|e| format!("making the upload folder {}: {e}", dir.display()))?;
        let base = base.trim_end_matches('/').to_owned();
        let host = base
            .split_once("://")
            .and_then(|(_, r)| r.split('/').next())
            .filter(|h| !h.is_empty())
            .ok_or_else(|| format!("the upload URL {base:?} has no host"))?
            .to_ascii_lowercase();
        let armory_base = match base.rsplit_once('/') {
            Some((parent, _)) if parent.len() > "https://".len() && parent.contains("://") => {
                format!("{parent}/a")
            }
            _ => format!("{base}/a"),
        };
        Ok(Self {
            dir,
            base,
            host,
            armory_base,
            max,
        })
    }

    /// The limits [`Accounts`](site_accounts::Accounts) keeps.
    pub fn limits(&self) -> UploadLimits {
        UploadLimits {
            per_day: PER_DAY,
            bytes: STORAGE,
            site_bytes: self.max,
        }
    }

    /// Whether the disk keeps [`FREE_FLOOR`] free after `size` more bytes. Where the system
    /// cannot say, the site's own cap is the limit.
    fn room_on_disk(&self, size: u64) -> bool {
        free_space(&self.dir).is_none_or(|free| free >= FREE_FLOOR.saturating_add(size))
    }

    fn url(&self, name: &str) -> String {
        format!("{}/{name}", self.base)
    }

    /// Where an Armory file is served.
    pub fn armory_url(&self, name: &str) -> String {
        format!("{}/{name}", self.armory_base)
    }

    /// The folder Armory files are kept in.
    pub(crate) fn armory_dir(&self) -> PathBuf {
        self.dir.join(ARMORY_DIR)
    }

    /// The most all uploads and Armory files together may hold.
    pub(crate) fn max(&self) -> i64 {
        self.max
    }

    /// Whether the disk keeps [`FREE_FLOOR`] free after `size` more bytes.
    pub(crate) fn has_room(&self, size: u64) -> bool {
        self.room_on_disk(size)
    }

    /// Housekeeping: removes uploads older than [`KEEP_DAYS`], and files in the folder that no
    /// account holds (its account was removed, or an upload stopped half way) once they are an
    /// hour old. Returns how many files were removed.
    pub fn tidy(&self, accounts: &site_accounts::Accounts) -> Result<usize, String> {
        let mut removed = 0;
        for name in accounts
            .prune_uploads(KEEP_DAYS)
            .map_err(|e| e.to_string())?
        {
            if std::fs::remove_file(self.dir.join(&name)).is_ok() {
                removed += 1;
            }
        }
        let entries = std::fs::read_dir(&self.dir).map_err(|e| e.to_string())?;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let ours = is_upload_name(name) || name.starts_with(".part-");
            let old = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age.as_secs() > 3600);
            if ours
                && old
                && !(is_upload_name(name) && accounts.upload_exists(name).unwrap_or(true))
                && std::fs::remove_file(entry.path()).is_ok()
            {
                removed += 1;
            }
        }
        // Armory files: those nothing names any more, then strays no record knows.
        for name in accounts.prune_armory_files().map_err(|e| e.to_string())? {
            if std::fs::remove_file(self.armory_dir().join(&name)).is_ok() {
                removed += 1;
            }
        }
        let entries = std::fs::read_dir(self.armory_dir()).map_err(|e| e.to_string())?;
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            let ours = is_armory_name(name) || name.starts_with(".part-");
            let old = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age.as_secs() > 3600);
            if ours
                && old
                && !(is_armory_name(name) && accounts.armory_file_known(name).unwrap_or(true))
                && std::fs::remove_file(entry.path()).is_ok()
            {
                removed += 1;
            }
        }
        Ok(removed)
    }
}

/// What an upload is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// A map (`.lvl`), for `set_arena_map`.
    Map,
    /// A level file (`.lvz`), for `add_arena_file`.
    File,
    /// A cosmetic pack (`.zip`), for `set_arena_pack`.
    Pack,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Map => "map",
            Kind::File => "file",
            Kind::Pack => "pack",
        }
    }

    fn extension(self) -> &'static str {
        match self {
            Kind::Map => "lvl",
            Kind::File => "lvz",
            Kind::Pack => "zip",
        }
    }

    /// The most an upload of this kind may be.
    pub fn max(self) -> usize {
        match self {
            Kind::Map => MAP_MAX,
            Kind::File => FILE_MAX,
            Kind::Pack => PACK_MAX,
        }
    }

    /// Why `bytes` is not a file of this kind, if it is not. The zone checks it again in full
    /// (a level file's sections unpacked, a pack's every entry); this refuses what plainly is
    /// not one before the site keeps it.
    pub fn check(self, bytes: &[u8]) -> Result<(), &'static str> {
        match self {
            Kind::Map => check_map(bytes),
            Kind::File => check_lvz(bytes),
            Kind::Pack => check_zip(bytes),
        }
    }
}

#[cfg(unix)]
fn free_space(dir: &FsPath) -> Option<u64> {
    let s = rustix::fs::statvfs(dir).ok()?;
    Some(s.f_bavail.saturating_mul(s.f_frsize))
}

#[cfg(not(unix))]
fn free_space(_: &FsPath) -> Option<u64> {
    None
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    let s = b.get(at..at.checked_add(4)?)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

/// zone-link 0.4.0 "Files": an optional `BM` tileset, then whole 4-byte tiles, each on the map.
pub(crate) fn check_map(b: &[u8]) -> Result<(), &'static str> {
    let start = if b.starts_with(b"BM") {
        let len = u32_at(b, 2).ok_or("The map's tileset is cut short.")? as usize;
        if len < 14 || len > b.len() {
            return Err("The map's tileset says a length the file does not have.");
        }
        len
    } else {
        0
    };
    let tiles = &b[start..];
    if !tiles.len().is_multiple_of(4) {
        return Err("The map's tiles are not whole 4-byte entries.");
    }
    for t in tiles.as_chunks::<4>().0 {
        let v = u32::from_le_bytes(*t);
        let (x, y, tile) = (v & 0xFFF, (v >> 12) & 0xFFF, v >> 24);
        if x > 1023 || y > 1023 || tile == 0 {
            return Err("The map has a tile off the map, or an empty one.");
        }
    }
    Ok(())
}

/// zone-link 0.4.0 "Files", checks 1 to 5: the headers alone, nothing unpacked.
pub(crate) fn check_lvz(b: &[u8]) -> Result<(), &'static str> {
    const BAD: &str = "This is not a level file (.lvz).";
    if !b.starts_with(b"CONT") {
        return Err(BAD);
    }
    let count = u32_at(b, 4).ok_or(BAD)?;
    if !(1..=1024).contains(&count) {
        return Err("A level file has 1 to 1024 sections.");
    }
    let mut at = 8usize;
    let mut unpacked = 0u64;
    for _ in 0..count {
        if b.get(at..at + 4) != Some(b"CONT") {
            return Err(BAD);
        }
        let len = u32_at(b, at + 4).ok_or(BAD)?;
        let packed = u32_at(b, at + 12).ok_or(BAD)? as usize;
        at += 16;
        let name_end = b
            .get(at..)
            .and_then(|r| r.iter().take(256).position(|&c| c == 0))
            .ok_or("A section of the level file has no name, or one too long.")?;
        let name = &b[at..at + name_end];
        if name
            .iter()
            .any(|&c| c < 0x20 || matches!(c, b'/' | b'\\' | b':'))
            || name == b"."
            || name == b".."
        {
            return Err("A section of the level file has a name that is not allowed.");
        }
        at += name_end + 1;
        at = at
            .checked_add(packed)
            .filter(|end| *end <= b.len())
            .ok_or("A section of the level file is cut short.")?;
        unpacked += u64::from(len);
        if unpacked > LVZ_UNPACKED_MAX {
            return Err("The level file unpacks to more than 16 MiB.");
        }
    }
    if at != b.len() {
        return Err("Something follows the level file's last section.");
    }
    Ok(())
}

/// A zip archive: a local file header first and an end of central directory near the end. The
/// zone checks the pack itself (its manifest, its entries, that it is cosmetic only).
fn check_zip(b: &[u8]) -> Result<(), &'static str> {
    const BAD: &str = "This is not a pack (.zip).";
    if !b.starts_with(b"PK\x03\x04") || b.len() < 22 {
        return Err(BAD);
    }
    // The end record is 22 bytes and a comment of at most 65535.
    let from = b.len().saturating_sub(22 + 65_535);
    if !b[from..].windows(4).any(|w| w == b"PK\x05\x06") {
        return Err(BAD);
    }
    Ok(())
}

/// The sub-folder of the uploads folder Armory files are kept in.
pub const ARMORY_DIR: &str = "armory";

fn is_random_name(name: &str, extensions: &[&str]) -> bool {
    let Some((stem, ext)) = name.split_once('.') else {
        return false;
    };
    stem.len() == 32
        && stem
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
        && extensions.contains(&ext)
}

/// `<32 hex digits>.lvl|lvz|zip`: the only names the site serves under `/u/`.
pub fn is_upload_name(name: &str) -> bool {
    is_random_name(name, &["lvl", "lvz", "zip"])
}

/// `<32 hex digits>.lvl|lvz|bmp|png`: the only names the site serves under `/a/`.
pub fn is_armory_name(name: &str) -> bool {
    is_random_name(name, &["lvl", "lvz", "bmp", "png"])
}

/// A new random file name with this extension.
pub(crate) fn random_name(extension: &str) -> Option<String> {
    let mut rnd = [0u8; 16];
    getrandom::fill(&mut rnd).ok()?;
    Some(format!("{}.{extension}", site_link::proto::hex(&rnd)))
}

pub(crate) fn uploads(st: &AppState) -> ApiResult<std::sync::Arc<Uploads>> {
    st.0.uploads.clone().ok_or_else(|| {
        ApiError::new(
            StatusCode::NOT_FOUND,
            "not_found",
            "This site does not take uploads.",
        )
    })
}

fn too_large(kind: Kind) -> ApiError {
    ApiError::new(
        StatusCode::PAYLOAD_TOO_LARGE,
        "too_large",
        format!(
            "A {} may be at most {} MiB.",
            kind.name(),
            kind.max() / (1024 * 1024)
        ),
    )
}

fn shown(u: &Uploads, up: &Upload) -> serde_json::Value {
    json!({
        "name": up.name,
        "kind": up.kind,
        "url": u.url(&up.name),
        "size": up.size,
        "sha256": up.sha256,
        "created_at": up.created_at,
        "expires_at": up.created_at + KEEP_DAYS * 86_400,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UploadQuery {
    kind: Kind,
}

/// `POST /api/me/uploads?kind=map|file|pack`, the file as the body: keeps it and answers
/// `{url, sha256, size, ...}` for an owner write to name.
pub(crate) async fn upload(
    State(st): State<AppState>,
    headers: HeaderMap,
    query: Result<Query<UploadQuery>, axum::extract::rejection::QueryRejection>,
    body: Body,
) -> ApiResult<Response> {
    let up = uploads(&st)?;
    let Query(q) = query.map_err(|_| {
        ApiError::bad_request_text("Say what the upload is: ?kind=map, file or pack.")
    })?;
    let acct = session_account(&st, &headers).await?;
    // Only the site's own pages upload: the general check lets a request without an Origin
    // through, this one does not.
    if headers.get(header::ORIGIN).is_none() {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "bad_origin",
            "This request did not say which site it came from.",
        ));
    }
    // Uploads are for what owners write into their arenas: only a player who owns an arena,
    // or has asked for one, in a linked zone may upload.
    let owner = match st.link() {
        Some(link) => {
            let id = acct.id;
            tokio::task::spawn_blocking(move || link.owns_arena(id))
                .await
                .map_err(|_| ApiError::internal())?
                .map_err(|e| {
                    tracing::error!(target: "uploads", "storage: {e}");
                    ApiError::internal()
                })?
        }
        None => false,
    };
    if !owner {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "not_an_owner",
            "Uploads are for arena owners: own an arena in a linked zone, or ask for one, first.",
        ));
    }
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok());
    if declared.is_some_and(|n| n > q.kind.max()) {
        return Err(too_large(q.kind));
    }
    let id = acct.id;
    let size = declared.unwrap_or(0) as i64;
    let limits = up.limits();
    run(&st, move |a| a.upload_room(id, size, limits)).await?;
    take_all(&st, &[(Scope::Uploads, &id.to_string())])?;
    let bytes = axum::body::to_bytes(body, q.kind.max())
        .await
        .map_err(|_| too_large(q.kind))?;
    if bytes.is_empty() {
        return Err(ApiError::bad_request_text("The upload is empty."));
    }
    if !up.room_on_disk(bytes.len() as u64) {
        tracing::warn!(target: "uploads", "an upload was refused: the disk is nearly full");
        return Err(site_accounts::Error::UploadLimit(site_accounts::UploadLimit::Site).into());
    }
    q.kind
        .check(&bytes)
        .map_err(|why| ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "invalid_file", why))?;
    let sha256 = site_link::proto::hex(&Sha256::digest(&bytes));
    let mut rnd = [0u8; 16];
    getrandom::fill(&mut rnd).map_err(|_| ApiError::internal())?;
    let name = format!("{}.{}", site_link::proto::hex(&rnd), q.kind.extension());
    let row = Upload {
        name: name.clone(),
        kind: q.kind.name().into(),
        size: bytes.len() as i64,
        sha256,
        created_at: 0,
    };
    // Written aside first, recorded, then put in place: a name is served only once it is whole
    // and recorded, and a refusal leaves nothing behind.
    let part = up.dir.join(format!(".part-{name}"));
    let (p, b) = (part.clone(), bytes.clone());
    tokio::task::spawn_blocking(move || write_new(&p, &b))
        .await
        .map_err(|_| ApiError::internal())?
        .map_err(|e| {
            tracing::error!(target: "uploads", "writing an upload: {e}");
            ApiError::internal()
        })?;
    let r = row.clone();
    let kept = match run(&st, move |a| a.add_upload(id, &r, limits)).await {
        Ok(k) => k,
        Err(e) => {
            let _ = std::fs::remove_file(&part);
            return Err(e);
        }
    };
    if let Err(e) = std::fs::rename(&part, up.dir.join(&name)) {
        tracing::error!(target: "uploads", "putting an upload in place: {e}");
        let _ = std::fs::remove_file(&part);
        let n = name.clone();
        run(&st, move |a| a.remove_upload(id, &n)).await.ok();
        return Err(ApiError::internal());
    }
    tracing::info!(target: "uploads", account = id, kind = q.kind.name(), size = kept.size, "upload kept");
    Ok((StatusCode::CREATED, Json(shown(&up, &kept))).into_response())
}

pub(crate) fn write_new(path: &FsPath, bytes: &[u8]) -> std::io::Result<()> {
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    f.write_all(bytes)?;
    f.sync_all()
}

/// `GET /api/me/uploads`: the account's uploads, newest first, and its limits.
pub(crate) async fn list(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Json<serde_json::Value>> {
    let up = uploads(&st)?;
    let acct = session_account(&st, &headers).await?;
    let id = acct.id;
    let rows = run(&st, move |a| a.uploads(id)).await?;
    Ok(Json(json!({
        "uploads": rows.iter().map(|r| shown(&up, r)).collect::<Vec<_>>(),
        "limits": {
            "map": MAP_MAX, "file": FILE_MAX, "pack": PACK_MAX,
            "per_day": PER_DAY, "storage": STORAGE, "keep_days": KEEP_DAYS,
        },
    })))
}

/// `DELETE /api/me/uploads/{name}`: removes one of the account's uploads. A zone that fetched it
/// keeps its copy.
pub(crate) async fn remove(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> ApiResult<StatusCode> {
    let up = uploads(&st)?;
    let acct = session_account(&st, &headers).await?;
    if !is_upload_name(&name) {
        return Err(site_accounts::Error::NoSuchUpload.into());
    }
    let (id, n) = (acct.id, name.clone());
    run(&st, move |a| a.remove_upload(id, &n)).await?;
    let _ = std::fs::remove_file(up.dir.join(&name));
    Ok(StatusCode::NO_CONTENT)
}

/// `GET /u/{name}`: an upload, only ever as a download.
pub(crate) async fn serve(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Response {
    let Ok(up) = uploads(&st) else {
        return crate::not_found().await.into_response();
    };
    // Only on the upload host: never the site's own, whatever a proxy sends here.
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !host.eq_ignore_ascii_case(&up.host) || !is_upload_name(&name) {
        return crate::not_found().await.into_response();
    }
    let n = name.clone();
    let known = run(&st, move |a| a.upload_exists(&n))
        .await
        .unwrap_or(false);
    let path = up.dir.join(&name);
    let bytes = match known {
        true => tokio::task::spawn_blocking(move || std::fs::read(path))
            .await
            .ok()
            .and_then(Result::ok),
        false => None,
    };
    let Some(bytes) = bytes else {
        return crate::not_found().await.into_response();
    };
    download(&name, bytes)
}

/// `GET /a/{name}`: an Armory file something still names, only ever as a download.
pub(crate) async fn serve_armory(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Response {
    let Ok(up) = uploads(&st) else {
        return crate::not_found().await.into_response();
    };
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if !host.eq_ignore_ascii_case(&up.host) {
        return crate::not_found().await.into_response();
    }
    match armory_download(&st, &name).await {
        Some(res) => res,
        None => crate::not_found().await.into_response(),
    }
}

/// An Armory file something still names, as a download; `None` when there is none by that name
/// (or no uploads at all). `/a/{name}` serves it on the uploads host, and the Armory and Foundry
/// `/file` routes on the site's own.
pub(crate) async fn armory_download(st: &AppState, name: &str) -> Option<Response> {
    let up = uploads(st).ok()?;
    if !is_armory_name(name) {
        return None;
    }
    let n = name.to_owned();
    if !run(st, move |a| a.armory_file_live(&n))
        .await
        .unwrap_or(false)
    {
        return None;
    }
    let path = up.armory_dir().join(name);
    let bytes = tokio::task::spawn_blocking(move || std::fs::read(path))
        .await
        .ok()?
        .ok()?;
    Some(download(name, bytes))
}

/// A file as a download that no browser shows as a page.
fn download(name: &str, bytes: Vec<u8>) -> Response {
    let mut res = bytes.into_response();
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    if let Ok(v) = HeaderValue::from_str(&format!("attachment; filename=\"{name}\"")) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; sandbox"),
    );
    h.insert(
        "cross-origin-resource-policy",
        HeaderValue::from_static("same-origin"),
    );
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tile(x: u32, y: u32, t: u32) -> [u8; 4] {
        (x | (y << 12) | (t << 24)).to_le_bytes()
    }

    #[test]
    fn a_map_is_whole_tiles_on_the_map_after_an_optional_tileset() {
        assert_eq!(check_map(b""), Ok(()), "no tiles is a map");
        let mut m = tile(0, 0, 1).to_vec();
        m.extend(tile(1023, 1023, 255));
        assert_eq!(check_map(&m), Ok(()));
        assert!(check_map(&tile(1024, 0, 1)).is_err(), "off the map");
        assert!(check_map(&tile(0, 0, 0)).is_err(), "an empty tile");
        assert!(check_map(&m[..7]).is_err(), "not whole entries");
        let mut bm = b"BM".to_vec();
        bm.extend(20u32.to_le_bytes());
        bm.resize(20, 0);
        bm.extend(tile(5, 5, 3));
        assert_eq!(check_map(&bm), Ok(()));
        let mut short = b"BM".to_vec();
        short.extend(13u32.to_le_bytes());
        short.resize(13, 0);
        assert!(check_map(&short).is_err(), "a tileset under 14 bytes");
        let mut long = b"BM".to_vec();
        long.extend(99u32.to_le_bytes());
        assert!(check_map(&long).is_err(), "a tileset past the end");
        assert!(check_map(b"<html>!!").is_err());
    }

    fn lvz(sections: &[(&[u8], u32, &[u8])]) -> Vec<u8> {
        let mut b = b"CONT".to_vec();
        b.extend((sections.len() as u32).to_le_bytes());
        for (name, len, data) in sections {
            b.extend(b"CONT");
            b.extend(len.to_le_bytes());
            b.extend(0u32.to_le_bytes());
            b.extend((data.len() as u32).to_le_bytes());
            b.extend(*name);
            b.push(0);
            b.extend(*data);
        }
        b
    }

    #[test]
    fn a_level_file_is_checked_from_its_headers_without_unpacking() {
        assert_eq!(check_lvz(&lvz(&[(b"a.bm2", 10, b"xyz")])), Ok(()));
        assert_eq!(check_lvz(&lvz(&[(b"", 0, b"")])), Ok(()), "an empty name");
        assert!(check_lvz(&lvz(&[])).is_err(), "no sections");
        assert!(check_lvz(&lvz(&[(b"../x", 1, b"a")])).is_err());
        assert!(check_lvz(&lvz(&[(b"a\\b", 1, b"a")])).is_err());
        assert!(check_lvz(&lvz(&[(b"c:x", 1, b"a")])).is_err());
        assert!(check_lvz(&lvz(&[(b"..", 1, b"a")])).is_err());
        assert!(check_lvz(&lvz(&[(b"a\x01", 1, b"a")])).is_err());
        let big = LVZ_UNPACKED_MAX as u32;
        assert!(check_lvz(&lvz(&[(b"a", big, b"a"), (b"b", 1, b"b")])).is_err());
        assert_eq!(check_lvz(&lvz(&[(b"a", big, b"a")])), Ok(()));
        let mut extra = lvz(&[(b"a", 1, b"a")]);
        extra.push(0);
        assert!(
            check_lvz(&extra).is_err(),
            "something after the last section"
        );
        let whole = lvz(&[(b"a", 1, b"abcdef")]);
        assert!(check_lvz(&whole[..whole.len() - 1]).is_err(), "cut short");
        let mut long = b"CONT".to_vec();
        long.extend(1u32.to_le_bytes());
        long.extend(b"CONT");
        long.extend([0u8; 12]);
        long.extend([b'a'; 300]);
        long.push(0);
        assert!(check_lvz(&long).is_err(), "a name over 255 bytes");
        assert!(check_lvz(b"PK\x03\x04").is_err());
    }

    #[test]
    fn a_pack_is_a_zip_archive() {
        let mut z = b"PK\x03\x04".to_vec();
        z.extend([0u8; 30]);
        z.extend(b"PK\x05\x06");
        z.extend([0u8; 18]);
        assert_eq!(check_zip(&z), Ok(()));
        assert!(check_zip(b"PK\x03\x04").is_err(), "no end record");
        assert!(check_zip(b"<!doctype html><script>alert(1)</script>").is_err());
    }

    #[test]
    fn only_random_names_of_the_three_kinds_are_served() {
        let n = "0123456789abcdef0123456789abcdef";
        assert!(is_upload_name(&format!("{n}.lvl")));
        assert!(is_upload_name(&format!("{n}.lvz")));
        assert!(is_upload_name(&format!("{n}.zip")));
        assert!(!is_upload_name(&format!("{n}.html")));
        assert!(!is_upload_name(&format!("{n}.lvl.html")));
        assert!(!is_upload_name(&format!("{}.lvl", n.to_uppercase())));
        assert!(!is_upload_name(&format!("{n}0.lvl")));
        assert!(!is_upload_name(&format!(".part-{n}.lvl")));
        assert!(!is_upload_name("../../etc/passwd"));
    }
}
