//! The site end of the zone link (spec `zone-link` 0.3.0; `docs/design/zone-link.md`).
//!
//! Zones dial in over a WebSocket and keep it open. A signed-in account gets a **claim code** to
//! link a zone (it then owns that zone on the site) or a **bind code** to bind one of its players
//! in an already linked zone. The site then relays requests from its pages down the zone's
//! connection, on behalf of one of the account's bindings: the read ops, and the feature ops
//! (install, update, configure, remove), whose `progress` it passes on, and the arena ops (ask for
//! an arena, and staff's decisions). The zone checks each one against its own staff groups and
//! records, and decides. The site keeps each zone's public arena log as the zone sends it
//! (`arena_event`), for the public arena list and log pages.
//!
//! This crate knows nothing of HTTP. A web server hands each WebSocket to [`Link::session`] and
//! pumps text frames between the socket and the [`ZoneSession`]; the account pages call
//! [`Link::new_code`], [`Link::zones`], [`Link::request`] and friends.
//!
//! The link's tables live in the site's database (schemas 3 and 5 of `site-accounts`). Zone secrets are
//! stored sealed with a key from the environment ([`LinkKey`]).

pub mod proto;
pub mod rights;
mod seal;

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use site_accounts::Clock;
use tokio::sync::{mpsc, oneshot};

pub use proto::{ArenaEvent, ArenaRecord, ErrorObj, Frame, Software};
pub use rights::MyRights;
pub use seal::LinkKey;

/// How long a claim or bind code works, in seconds (the spec's limit is 10 minutes).
pub const CODE_SECONDS: i64 = 600;
/// How long the site waits for a zone's answer to a relayed request.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// Requests in flight on one zone's connection at most (the spec's limit).
pub const MAX_IN_FLIGHT: usize = 8;
/// A connection that is not ready (proved or claimed) this long after it opened is closed.
pub const PRE_AUTH: Duration = Duration::from_secs(10);
/// At most this many connections may be open and not yet ready, across the site.
pub const MAX_UNREADY: usize = 64;
/// Failed bind codes a connection may send; it is closed at this many.
pub const BIND_TRIES_PER_CONNECTION: u32 = 5;
/// Wrong bind codes one of a zone's players (by name) may send in [`BIND_WINDOW`]; past this that
/// name's binds are refused, without looking at the code, until the window has passed. Other
/// players in the zone are not held up by one player's typos.
pub const BIND_TRIES_PER_NAME: u32 = 5;
/// Wrong bind codes a zone may send in [`BIND_WINDOW`] over all its connections and names; past
/// this all its binds are refused, without looking at the code, until the window has passed. It
/// is the bound on a zone that guesses (by making up names); far above what typos reach.
pub const BIND_TRIES_PER_ZONE: u32 = 60;
/// The window the bind limits count in, in seconds.
pub const BIND_WINDOW: i64 = 3600;
/// How long the site waits before answering a failed bind.
pub const BIND_FAIL_PAUSE: Duration = Duration::from_secs(1);
/// The operations of zone-link 0.1.0, and since 0.28.0 [`rights::OP`] (`my_rights`), all
/// read-only (scope `read`), that the site relays.
pub const READ_OPS: &[&str] = &[
    "zone_info",
    "list_arenas",
    "get_settings",
    "get_map",
    "list_files",
    rights::OP,
];
/// The feature operations of zone-link 0.2.0 (scope `features`) that the site relays, and since
/// 0.23.0 the zone-pack ops `list_zone_packs` and `configure_zone_pack`, which the zone allows
/// only to staff.
pub const FEATURE_OPS: &[&str] = &[
    "list_features",
    "check_feature",
    "install_feature",
    "configure_feature",
    "update_feature",
    "remove_feature",
    "feature_log",
    "list_zone_packs",
    "configure_zone_pack",
];
/// The arena operations of zone-link 0.3.0 (scope `arenas`) that the site relays. Any bound player
/// may use the first four; the zone allows the rest only to staff whose global group has
/// `zonelink_arenas` (and `revive_arena` to an archived arena's owner); since 0.20.1 also
/// `adopt_arena`, which gives an arena from the zone's own configuration its first owner; since
/// 0.21.0 also `create_arena`, which makes an arena for a staff player or another past every
/// limit, and `set_arena_limit` and `list_arena_limits`, a player's own limit. Since 0.4.0 the owner
/// writes and `arena_content`, and since 0.6.0 the [`BOT_OPS`], which the zone allows an arena's
/// owner in their own open arena and staff in any. Since 0.10.0 the [`COMOD_OPS`], which the
/// zone allows the owner and staff, and a co-moderator removing themselves. And the
/// [`OWNER_FEATURE_OPS`] of 0.5.0, which the zone allows an arena's owner (and since 0.10.0 its
/// co-moderators `set_arena_feature_settings`) for the features its operator lists. Since 0.16.0
/// the [`CONTROL_OPS`], which the zone allows the owner, its co-moderators (all but
/// `set_arena_privacy`) and staff. Since 0.27.0 the [`OWNER_SCRIPT_OPS`], and since 0.32.0 the
/// [`OWNER_TIMER_OPS`], which the zone allows an arena's owner and staff (a co-moderator only the
/// ones that read scripts, and timers as `arena_settings` says). Since 0.41.0 the
/// [`OWNER_LOOK_OPS`], an arena's own values for one of the zone's packs, read and set.
pub const ARENA_OPS: &[&str] = &[
    "request_arena",
    "arena_status",
    "list_my_arenas",
    "arena_log",
    "approve_arena",
    "decline_arena",
    "suspend_arena",
    "archive_arena",
    "revive_arena",
    "transfer_arena",
    "adopt_arena",
    "create_arena",
    "set_arena_limit",
    "list_arena_limits",
    "set_arena_settings",
    "set_arena_map",
    "add_arena_file",
    "remove_arena_file",
    "set_arena_pack",
    "arena_content",
    "list_bots",
    "set_bots",
    "add_arena_comod",
    "remove_arena_comod",
    "install_arena_feature",
    "set_arena_feature_settings",
    "remove_arena_feature",
    "arena_controls",
    "set_arena_privacy",
    "restart_arena",
    "cancel_restart",
    "set_arena_messages",
    "list_arena_scripts",
    "get_arena_script",
    "set_arena_script",
    "remove_arena_script",
    "set_arena_script_enabled",
    "arena_script_log",
    "wipe_arena_script_data",
    "get_arena_timers",
    "set_arena_timers",
    "arena_zone_packs",
    "set_arena_zone_pack",
];
/// The owner look ops of zone-link 0.41.0: the zone's packs that declare a look, with the values
/// set for the zone and for the arena (`arena_zone_packs`, which reads), and the arena's own
/// values for one of them set (`set_arena_zone_pack`, an owner write unless it is a dry run).
pub const OWNER_LOOK_OPS: &[&str] = &["arena_zone_packs", "set_arena_zone_pack"];
/// The arena ops that take `dry_run`: since zone-link 0.14.0 `set_arena_settings`, since 0.30.0
/// `set_arena_feature_settings` and since 0.41.0 `set_arena_zone_pack`. A dry run changes, counts,
/// logs and appends nothing at the zone, so the site relays it as a read ([`dry_runs`]).
pub const DRY_RUN_OPS: &[&str] = &[
    "set_arena_settings",
    "set_arena_feature_settings",
    "set_arena_zone_pack",
];
/// Whether `op` with `args` is a dry run: one of the [`DRY_RUN_OPS`] with `dry_run` `true`.
pub fn dry_runs(op: &str, args: &Map<String, Value>) -> bool {
    DRY_RUN_OPS.contains(&op) && args.get("dry_run") == Some(&Value::Bool(true))
}
/// The owner script ops of zone-link 0.27.0: an arena's Lua scripts listed, read, saved (the zone
/// compiles a source before it keeps it), removed, switched on and off, their log read, and their
/// data wiped. The three that read count nowhere; the four that change are owner writes.
pub const OWNER_SCRIPT_OPS: &[&str] = &[
    "list_arena_scripts",
    "get_arena_script",
    "set_arena_script",
    "remove_arena_script",
    "set_arena_script_enabled",
    "arena_script_log",
    "wipe_arena_script_data",
];
/// The owner timer ops of zone-link 0.32.0: an arena's HUD timers read, and replaced as a whole
/// list, an owner write.
pub const OWNER_TIMER_OPS: &[&str] = &["get_arena_timers", "set_arena_timers"];
/// The owner feature ops of zone-link 0.5.0: a game mode or other feature added to, configured in
/// or taken out of one owned arena. `install_arena_feature` fetches a bundle, so the site fills it
/// in from its catalogue as for `install_feature`, and follows its stages.
pub const OWNER_FEATURE_OPS: &[&str] = &[
    "install_arena_feature",
    "set_arena_feature_settings",
    "remove_arena_feature",
];
/// The bot ops of zone-link 0.6.0: an arena's headless bots, read and changed.
pub const BOT_OPS: &[&str] = &["list_bots", "set_bots"];
/// The co-moderator ops of zone-link 0.10.0: an arena's owner (or staff) naming and removing its
/// co-moderators, and a co-moderator stepping down.
pub const COMOD_OPS: &[&str] = &["add_arena_comod", "remove_arena_comod"];
/// The control ops of zone-link 0.16.0: an arena's privacy, restarts and messages, read with
/// `arena_controls` and changed with the other four.
pub const CONTROL_OPS: &[&str] = &[
    "arena_controls",
    "set_arena_privacy",
    "restart_arena",
    "cancel_restart",
    "set_arena_messages",
];
/// The owner writes of zone-link 0.4.0: an arena's owner (or staff) changing the arena itself.
/// Since 0.6.0 `set_bots` too, and since 0.10.0 `add_arena_comod`, which the zone counts towards
/// the same `WritesPerMinute`, so the site relays them under the same rules. (`remove_arena_comod`
/// is not counted there, so that a co-moderator can always step down.) The [`OWNER_FEATURE_OPS`]
/// count there too (zone-link 0.5.0), and so do the [`CONTROL_OPS`] that change something
/// (zone-link 0.16.0), the [`OWNER_SCRIPT_OPS`] that do (0.27.0), `set_arena_timers` (0.32.0)
/// and `set_arena_zone_pack` (0.41.0). A dry run of one counts nowhere ([`owner_writes`]).
pub const OWNER_WRITES: &[&str] = &[
    "set_arena_settings",
    "set_arena_map",
    "add_arena_file",
    "remove_arena_file",
    "set_arena_pack",
    "set_bots",
    "add_arena_comod",
    "install_arena_feature",
    "set_arena_feature_settings",
    "remove_arena_feature",
    "set_arena_privacy",
    "restart_arena",
    "cancel_restart",
    "set_arena_messages",
    "set_arena_script",
    "remove_arena_script",
    "set_arena_script_enabled",
    "wipe_arena_script_data",
    "set_arena_timers",
    "set_arena_zone_pack",
];
/// Whether `op` with `args` is an owner write the site counts as the zone's `WritesPerMinute`
/// does: one of the [`OWNER_WRITES`], and not a dry run.
pub fn owner_writes(op: &str, args: &Map<String, Value>) -> bool {
    OWNER_WRITES.contains(&op) && !dry_runs(op, args)
}
/// The arena ops that change a zone's records or an owned arena: `request_arena`, the staff ops
/// (since zone-link 0.21.0 `set_arena_limit` too, which changes a player's limit) and the owner
/// writes, but not a dry run of one ([`dry_runs`]).
pub fn changes_arenas(op: &str, args: &Map<String, Value>) -> bool {
    ARENA_OPS.contains(&op)
        && !dry_runs(op, args)
        && !matches!(
            op,
            "arena_status"
                | "list_my_arenas"
                | "arena_log"
                | "arena_content"
                | "list_bots"
                | "arena_controls"
                | "list_arena_limits"
                | "list_arena_scripts"
                | "get_arena_script"
                | "arena_script_log"
                | "get_arena_timers"
                | "arena_zone_packs"
        )
}
/// How long the site waits for an owner write that fetches a file: the zone gives the fetch 30
/// seconds in all, then checks the file and waits its turn to write it.
pub const OWNER_FETCH_TIMEOUT: Duration = Duration::from_secs(90);
/// Events of one zone's arena log the site keeps; older ones are pruned.
pub const ARENA_EVENTS_KEPT: i64 = 2000;
/// Owned arenas of one zone the site keeps; past this, those changed longest ago go first,
/// active arenas last.
pub const ARENAS_KEPT: i64 = 1000;
/// The most events one read of the public arena log gives (the zone's own `arena_log` limit).
pub const ARENA_LOG_PAGE: i64 = 200;
/// The most `arena_event` frames a zone sends when it catches the site up (zone-link 0.3.1). A
/// catch-up that sends this many may have stopped short: the site reads the rest.
pub const CATCH_UP_MAX: usize = 2000;
/// A zone's `arena_log` gives at most this many events a page.
pub const ZONE_LOG_PAGE: usize = 200;
/// The most pages the site reads to fill one gap in a zone's log (it keeps
/// [`ARENA_EVENTS_KEPT`] events anyway).
pub const FILL_PAGES: usize = 50;
/// The most arena records the site reads from one relayed answer.
const RECORDS_NOTED: usize = 64;

/// How long the site waits for a feature op that fetches a bundle (`check_feature`,
/// `install_feature`, `update_feature`): the zone may take 60 seconds to fetch, then checks it,
/// loads it in a throwaway host and waits up to 10 seconds per start.
pub const FETCHING_TIMEOUT: Duration = Duration::from_secs(180);
/// How long the site waits for `configure_feature` and `remove_feature`, which restart modules,
/// and for `configure_zone_pack` without `preview`.
pub const CHANGE_TIMEOUT: Duration = Duration::from_secs(60);

/// Whether `op` with `args` changes features (spec: `install_feature`, `update_feature`,
/// `remove_feature`, and `configure_feature` and, since 0.23.0, `configure_zone_pack` without
/// `preview`).
pub fn changes_features(op: &str, args: &Map<String, Value>) -> bool {
    match op {
        "install_feature" | "update_feature" | "remove_feature" => true,
        "configure_feature" | "configure_zone_pack" => !previews(args),
        _ => false,
    }
}

/// Whether a request's `args` ask for a preview, which changes nothing.
fn previews(args: &Map<String, Value>) -> bool {
    args.get("preview") == Some(&Value::Bool(true))
}

/// How long the site waits for `op` with `args`.
pub fn timeout_for(op: &str, args: &Map<String, Value>) -> Duration {
    match op {
        "configure_zone_pack" if previews(args) => REQUEST_TIMEOUT,
        "configure_zone_pack" => CHANGE_TIMEOUT,
        "check_feature" | "install_feature" | "update_feature" | "install_arena_feature" => {
            FETCHING_TIMEOUT
        }
        "configure_feature" | "remove_feature" => CHANGE_TIMEOUT,
        "set_arena_map" | "add_arena_file" | "set_arena_pack" => OWNER_FETCH_TIMEOUT,
        // The zone carries out arena changes one at a time, so one may wait its turn.
        op if changes_arenas(op, args) => CHANGE_TIMEOUT,
        _ => REQUEST_TIMEOUT,
    }
}

/// An arena's co-moderators as `link_arenas.comods` keeps them: a JSON list, or `NULL` for none.
fn comods_json(list: &[String]) -> Option<String> {
    (!list.is_empty()).then(|| Value::from(list.to_vec()).to_string())
}

/// The co-moderators in a `link_arenas.comods`: none for `NULL` or anything that is not a list of
/// names.
fn comods_from(stored: Option<&str>) -> Vec<String> {
    stored
        .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
        .unwrap_or_default()
}

/// An active owned arena, as the public arena list shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PublicArena {
    /// The arena's name.
    pub name: String,
    /// Its owner's player name, in lower case.
    pub owner: String,
    /// The owner's one-line description, when the site has seen it (events do not carry it).
    pub pitch: Option<String>,
    /// When it was created, in seconds since 1970-01-01 UTC, when the site has its event.
    pub created: Option<i64>,
    /// Its co-moderators (zone-link 0.10.0), player names in lower case, in the order they were
    /// added.
    pub comods: Vec<String>,
}

/// How long a zone's count of an arena's players is shown, in seconds: older counts are `null`.
pub const PLAYERS_FRESH: i64 = 600;
/// Entries one page of the arena directory holds unless asked for fewer.
pub const DIRECTORY_PAGE: usize = 50;
/// The most entries one page of the arena directory holds.
pub const DIRECTORY_PAGE_MAX: usize = 100;
/// The longest search, in characters.
pub const SEARCH_MAX: usize = 64;
/// The longest zone name kept, in characters.
pub const ZONE_NAME_MAX: usize = 64;
/// The most arenas of one `list_arenas` answer whose players are kept.
const PLAYERS_KEPT: usize = 512;

/// A zone in the arena directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DirectoryZone {
    /// The zone's id.
    pub id: String,
    /// Its name, as its last relayed `zone_info` gave it; `null` when the site has none.
    pub name: Option<String>,
}

/// An active owned arena in the public arena directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DirectoryEntry {
    /// The arena's zone.
    pub zone: DirectoryZone,
    /// The arena's name.
    pub arena: String,
    /// Its owner's player name, as the zone's log writes it.
    pub owner: String,
    /// The owner's one-line description, when the site has seen it.
    pub pitch: Option<String>,
    /// When it was created, in seconds since 1970-01-01 UTC, when the site has its event.
    pub created_at: Option<i64>,
    /// When its record last changed.
    pub changed_at: i64,
    /// Players in it, from an answer the site relayed in the last [`PLAYERS_FRESH`] seconds.
    pub players: Option<i64>,
    /// A link to play there, from the zone's `play_url` (zone-link 0.7.0), or `null` when the zone
    /// has given no valid one.
    pub join: Option<String>,
}

/// Where a page of the directory starts: after this entry, in the directory's order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectoryCursor {
    changed_at: i64,
    zone_id: String,
    name: String,
}

impl DirectoryCursor {
    /// From its text, `<changed_at>:<zone id>:<arena>` as a page's `next` gives it.
    pub fn parse(s: &str) -> Option<Self> {
        let mut it = s.splitn(3, ':');
        let changed_at = it.next()?;
        if changed_at.is_empty() || !changed_at.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let (zone_id, name) = (it.next()?, it.next()?);
        let changed_at = changed_at.parse().ok()?;
        (proto::is_identifier(zone_id) && proto::is_identifier(name)).then(|| Self {
            changed_at,
            zone_id: zone_id.to_owned(),
            name: name.to_owned(),
        })
    }

    fn text(e: &DirectoryEntry) -> String {
        format!("{}:{}:{}", e.changed_at, e.zone.id, e.arena)
    }
}

/// A question to the arena directory.
#[derive(Debug, Clone, Default)]
pub struct DirectoryQuery {
    /// Only this zone's arenas.
    pub zone: Option<String>,
    /// Only arenas whose name or pitch holds this, without regard to the case of ASCII letters.
    pub q: Option<String>,
    /// Only the arena of exactly this name, without regard to the case of ASCII letters.
    pub name: Option<String>,
    /// The page after this entry.
    pub after: Option<DirectoryCursor>,
    /// At most this many, 1 to [`DIRECTORY_PAGE_MAX`].
    pub limit: usize,
    /// The signed-in account asking, if any: its own hidden and invite-only arenas (as owner or
    /// co-moderator, by a binding in the arena's zone) are listed for it too.
    pub viewer: Option<i64>,
    /// Only arenas this Foundation pilot name owns, without regard to the case of ASCII letters: the
    /// arena's owner is that name, and in the arena's zone that name is bound to the account that
    /// holds the pilot name now. A zone's player of the same name who isn't that pilot doesn't
    /// count, and neither do the account's other names.
    pub owner: Option<String>,
}

/// Something the link could not do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkError {
    /// The database failed; details are in the log.
    Internal,
    /// No such zone among this account's, or no such binding of this account.
    NotFound,
    /// The account has no binding in this zone to act as.
    NoBinding,
    /// The zone is not connected now.
    Offline,
    /// The zone has as many requests in flight as it takes.
    Busy,
    /// The zone did not answer in time.
    Timeout,
    /// The site does not relay that operation.
    UnknownOp,
    /// The zone answered with an error.
    Zone(ErrorObj),
    /// The zone's answer is not what the op answers (so far only checked for `my_rights`).
    BadAnswer,
}

impl From<rusqlite::Error> for LinkError {
    fn from(e: rusqlite::Error) -> Self {
        tracing::error!(target: "link", "storage: {e}");
        LinkError::Internal
    }
}

/// What a claim or bind code does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodeKind {
    /// Links a zone to the account (and binds the player who typed it, if a player did).
    Claim,
    /// Binds the player who types it, in a linked zone, to the account.
    Bind,
}

impl CodeKind {
    fn as_str(self) -> &'static str {
        match self {
            CodeKind::Claim => "claim",
            CodeKind::Bind => "bind",
        }
    }
}

/// A new code, shown once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NewCode {
    /// What it does.
    pub kind: CodeKind,
    /// The code as a person types it: two groups of four (`7KQ2-M9XD`).
    pub code: String,
    /// When it stops working (Unix seconds).
    pub expires_at: i64,
}

/// One of an account's bindings in a zone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BindingView {
    /// The binding id.
    pub binding: String,
    /// The player's name in the zone.
    pub name: String,
    /// When it was made (Unix seconds).
    pub bound_at: i64,
}

/// A zone as an account sees it: one it owns, or one it has a binding in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ZoneView {
    /// The zone id.
    pub zone_id: String,
    /// Whether this account linked it (and may revoke it).
    pub owner: bool,
    /// Whether it is connected now.
    pub online: bool,
    /// Its server software, as it last said (`name version`).
    pub software: String,
    /// The operations it said it implements, while it is connected.
    pub ops: Vec<String>,
    /// The scopes it allows, while it is connected.
    pub scopes: Vec<String>,
    /// When it was linked (Unix seconds).
    pub linked_at: i64,
    /// When it last connected, if it has since being linked.
    pub seen_at: Option<i64>,
    /// This account's bindings there.
    pub bindings: Vec<BindingView>,
}

/// What a connection's driver must send to the zone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Out {
    /// A text frame.
    Text(String),
    /// Close the connection (after sending what came before).
    Close,
    /// Wait this long before sending what comes after (it slows down guessing).
    Pause(Duration),
}

/// A zone's answer to one request.
pub type Answer = Result<Map<String, Value>, ErrorObj>;

/// One request waiting for its `res`, and where its `progress` stages go.
struct Waiting {
    answer: oneshot::Sender<Answer>,
    progress: Option<mpsc::Sender<String>>,
    /// The last stage passed on, as its place in [`proto::STAGES`].
    stage: Option<usize>,
}

type Pending = HashMap<String, Waiting>;

/// A request sent to a zone: its `progress` stages as they come, then its answer
/// ([`Link::answer`]).
pub struct Call {
    zone_id: String,
    id: String,
    timeout: Duration,
    answer: oneshot::Receiver<Answer>,
    /// The stages the zone reports, each at most once and in order (`fetching`, `checking`,
    /// `installing`, `starting`). Closes when the answer comes.
    pub progress: mpsc::Receiver<String>,
}

/// A connected, ready zone.
struct Live {
    conn: u64,
    out: mpsc::UnboundedSender<Out>,
    pending: Pending,
    ops: Vec<String>,
    scopes: Vec<String>,
    next_req: u64,
    /// Whether this connection's `arena_event` frames carry `record` (zone-link 0.3.1).
    sends_records: bool,
}

/// The link service.
pub struct Link {
    db: Mutex<Connection>,
    key: LinkKey,
    clock: Arc<dyn Clock>,
    live: Mutex<HashMap<String, Live>>,
    next_conn: AtomicU64,
    /// Connections open and not yet ready.
    unready: AtomicUsize,
    /// Per zone: the start of its bind window and its failed binds in it.
    bind_misses: Mutex<HashMap<String, (i64, u32)>>,
    /// Zones whose arena log the site is reading with `arena_log` now, one read at a time.
    filling: Mutex<HashSet<String>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // SQLite stays consistent, and the live map holds no invariant a panic could break.
    m.lock().unwrap_or_else(|p| p.into_inner())
}

fn random<const N: usize>() -> Option<[u8; N]> {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).ok().map(|()| b)
}

fn code_hash(normal: &str) -> [u8; 32] {
    Sha256::digest(normal.as_bytes()).into()
}

/// A new code: 40 random bits in Crockford's base 32, in normal form.
fn new_code_text() -> Option<String> {
    let b = random::<5>()?;
    let n = b.iter().fold(0u64, |n, &x| (n << 8) | u64::from(x));
    Some(
        (0..8)
            .rev()
            .map(|i| proto::ALPHABET[((n >> (i * 5)) & 31) as usize] as char)
            .collect(),
    )
}

fn new_id(prefix: char) -> Option<String> {
    Some(format!("{prefix}{}", proto::hex(&random::<8>()?)))
}

fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

impl Link {
    /// Opens the site's database at `path` (already at the current schema).
    pub fn open(path: &Path, key: LinkKey, clock: Arc<dyn Clock>) -> rusqlite::Result<Self> {
        let db = Connection::open(path)?;
        db.execute_batch("PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;")?;
        let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version != site_accounts::store::SCHEMA_VERSION {
            return Err(rusqlite::Error::ToSqlConversionFailure(
                format!(
                    "the database is schema {version}, but the link needs {}; \
                     open it with the accounts store first",
                    site_accounts::store::SCHEMA_VERSION
                )
                .into(),
            ));
        }
        Ok(Self {
            db: Mutex::new(db),
            key,
            clock,
            live: Mutex::new(HashMap::new()),
            next_conn: AtomicU64::new(1),
            unready: AtomicUsize::new(0),
            bind_misses: Mutex::new(HashMap::new()),
            filling: Mutex::new(HashSet::new()),
        })
    }

    // --- for the account pages ----------------------------------------------------------------

    /// A new claim or bind code for an account, valid [`CODE_SECONDS`].
    pub fn new_code(&self, account_id: i64, kind: CodeKind) -> Result<NewCode, LinkError> {
        let code = new_code_text().ok_or(LinkError::Internal)?;
        let now = self.clock.now();
        let expires_at = now + CODE_SECONDS;
        lock(&self.db).execute(
            "INSERT INTO link_codes (hash, kind, account_id, created_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                &code_hash(&code)[..],
                kind.as_str(),
                account_id,
                now,
                expires_at
            ],
        )?;
        Ok(NewCode {
            kind,
            code: format!("{}-{}", &code[..4], &code[4..]),
            expires_at,
        })
    }

    /// The zones an account owns or has bindings in, by zone id.
    pub fn zones(&self, account_id: i64) -> Result<Vec<ZoneView>, LinkError> {
        let db = lock(&self.db);
        let mut st = db.prepare(
            "SELECT zone_id, owner_id, software, linked_at, seen_at FROM link_zones
             WHERE owner_id = ?1
                OR zone_id IN (SELECT zone_id FROM link_bindings WHERE account_id = ?1)
             ORDER BY zone_id",
        )?;
        let rows: Vec<(String, i64, String, i64, Option<i64>)> = st
            .query_map(params![account_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let mut bst = db.prepare(
            "SELECT binding_id, zone_name, bound_at FROM link_bindings
             WHERE zone_id = ?1 AND account_id = ?2 ORDER BY bound_at, binding_id",
        )?;
        let live = lock(&self.live);
        let mut out = Vec::with_capacity(rows.len());
        for (zone_id, owner_id, software, linked_at, seen_at) in rows {
            let bindings = bst
                .query_map(params![zone_id, account_id], |r| {
                    Ok(BindingView {
                        binding: r.get(0)?,
                        name: r.get(1)?,
                        bound_at: r.get(2)?,
                    })
                })?
                .collect::<rusqlite::Result<_>>()?;
            let l = live.get(&zone_id);
            out.push(ZoneView {
                owner: owner_id == account_id,
                online: l.is_some(),
                software,
                ops: l.map(|l| l.ops.clone()).unwrap_or_default(),
                scopes: l.map(|l| l.scopes.clone()).unwrap_or_default(),
                linked_at,
                seen_at,
                bindings,
                zone_id,
            });
        }
        Ok(out)
    }

    /// Revokes a zone the account owns: forgets it, its secret and its bindings, and tells it
    /// `revoked` if it is connected. A zone that dials in later is refused.
    pub fn revoke(&self, account_id: i64, zone_id: &str) -> Result<(), LinkError> {
        let n = lock(&self.db).execute(
            "DELETE FROM link_zones WHERE zone_id = ?1 AND owner_id = ?2",
            params![zone_id, account_id],
        )?;
        if n == 0 {
            return Err(LinkError::NotFound);
        }
        tracing::info!(target: "link", zone = zone_id, "zone revoked by its owner");
        if let Some(l) = lock(&self.live).remove(zone_id) {
            let _ = l.out.send(Out::Text(Frame::Revoked.to_text()));
            let _ = l.out.send(Out::Close);
        }
        Ok(())
    }

    /// Deletes one of the account's bindings on the site. (The zone keeps its record until its
    /// operator removes it; the site never uses this binding again.)
    pub fn unbind(&self, account_id: i64, binding: &str) -> Result<(), LinkError> {
        let n = lock(&self.db).execute(
            "DELETE FROM link_bindings WHERE binding_id = ?1 AND account_id = ?2",
            params![binding, account_id],
        )?;
        if n == 0 {
            Err(LinkError::NotFound)
        } else {
            Ok(())
        }
    }

    /// Relays a request to a zone, as one of the account's bindings there (`binding`, or the
    /// first one), and waits for the answer ([`timeout_for`] the op and its args).
    pub async fn request(
        &self,
        account_id: i64,
        zone_id: &str,
        binding: Option<&str>,
        op: &str,
        args: Map<String, Value>,
    ) -> Result<Map<String, Value>, LinkError> {
        let call = self.send(account_id, zone_id, binding, op, args)?;
        self.answer(call).await
    }

    /// Sends a request to a zone, as one of the account's bindings there (`binding`, or the
    /// first one), without waiting: the [`Call`] gives its progress, and [`Link::answer`] its
    /// answer. Only [`READ_OPS`], [`FEATURE_OPS`] and [`ARENA_OPS`] are relayed; what the request
    /// may do is the zone's to decide.
    pub fn send(
        &self,
        account_id: i64,
        zone_id: &str,
        binding: Option<&str>,
        op: &str,
        args: Map<String, Value>,
    ) -> Result<Call, LinkError> {
        if !READ_OPS.contains(&op) && !FEATURE_OPS.contains(&op) && !ARENA_OPS.contains(&op) {
            return Err(LinkError::UnknownOp);
        }
        let binding = self.binding_for(account_id, zone_id, binding)?;
        self.send_on(zone_id, binding, op, args)
    }

    /// Since zone-link 0.28.0: what the account's player in a zone (`binding`, or its first
    /// binding there) may do there, asked of the zone now and kept nowhere. `Ok(None)` when the
    /// zone does not offer `my_rights` (it is older), so a page offers its tools as before; a
    /// zone's refusal is [`LinkError::Zone`], an answer that is not a `my_rights` result
    /// [`LinkError::BadAnswer`]. Each op is still the zone's to decide.
    pub async fn my_rights(
        &self,
        account_id: i64,
        zone_id: &str,
        binding: Option<&str>,
    ) -> Result<Option<MyRights>, LinkError> {
        let binding = self.binding_for(account_id, zone_id, binding)?;
        let offered = lock(&self.live)
            .get(zone_id)
            .ok_or(LinkError::Offline)?
            .ops
            .iter()
            .any(|o| o == rights::OP);
        if !offered {
            return Ok(None);
        }
        let call = self.send_on(zone_id, binding, rights::OP, Map::new())?;
        let ok = self.answer(call).await?;
        rights::parse(&ok).map(Some).ok_or(LinkError::BadAnswer)
    }

    /// The account's binding to act as in a zone: `binding`, which must be one of the account's
    /// there, or else its first there.
    fn binding_for(
        &self,
        account_id: i64,
        zone_id: &str,
        binding: Option<&str>,
    ) -> Result<String, LinkError> {
        let binding: Option<String> = lock(&self.db)
            .query_row(
                "SELECT binding_id FROM link_bindings
                 WHERE zone_id = ?1 AND account_id = ?2 AND (?3 IS NULL OR binding_id = ?3)
                 ORDER BY bound_at, binding_id LIMIT 1",
                params![zone_id, account_id, binding],
                |r| r.get(0),
            )
            .optional()?;
        match binding {
            Some(b) => Ok(b),
            None if self.visible(account_id, zone_id)? => Err(LinkError::NoBinding),
            None => Err(LinkError::NotFound),
        }
    }

    /// Sends a request to a zone as `binding`.
    fn send_on(
        &self,
        zone_id: &str,
        binding: String,
        op: &str,
        args: Map<String, Value>,
    ) -> Result<Call, LinkError> {
        let mut live = lock(&self.live);
        let l = live.get_mut(zone_id).ok_or(LinkError::Offline)?;
        if l.pending.len() >= MAX_IN_FLIGHT {
            return Err(LinkError::Busy);
        }
        l.next_req += 1;
        let id = format!("r{}", l.next_req);
        let (tx, rx) = oneshot::channel();
        // Each stage is passed on at most once, so the channel holds them all.
        let (ptx, prx) = mpsc::channel(proto::STAGES.len());
        l.pending.insert(
            id.clone(),
            Waiting {
                answer: tx,
                progress: Some(ptx),
                stage: None,
            },
        );
        let timeout = timeout_for(op, &args);
        {
            let req = Frame::Req {
                id: id.clone(),
                op: op.to_owned(),
                binding,
                args,
            };
            if l.out.send(Out::Text(req.to_text())).is_err() {
                l.pending.remove(&id);
                return Err(LinkError::Offline);
            }
        }
        Ok(Call {
            zone_id: zone_id.to_owned(),
            id,
            timeout,
            answer: rx,
            progress: prx,
        })
    }

    /// Waits for the answer to a request sent with [`Link::send`].
    pub async fn answer(&self, call: Call) -> Result<Map<String, Value>, LinkError> {
        let Call {
            zone_id,
            id,
            timeout,
            answer,
            ..
        } = call;
        match tokio::time::timeout(timeout, answer).await {
            Ok(Ok(Ok(ok))) => Ok(ok),
            Ok(Ok(Err(e))) => Err(LinkError::Zone(e)),
            Ok(Err(_)) => Err(LinkError::Offline), // the connection went away
            Err(_) => {
                if let Some(l) = lock(&self.live).get_mut(&zone_id) {
                    l.pending.remove(&id);
                }
                Err(LinkError::Timeout)
            }
        }
    }

    /// Waits for the answer to `call`, sending each progress stage to `on_stage` as it comes.
    pub async fn answer_with_progress(
        &self,
        mut call: Call,
        mut on_stage: impl FnMut(String),
    ) -> Result<Map<String, Value>, LinkError> {
        let deadline = tokio::time::Instant::now() + call.timeout;
        loop {
            tokio::select! {
                s = call.progress.recv() => match s {
                    Some(s) => on_stage(s),
                    // The answer came (or the zone went): no more stages.
                    None => break,
                },
                () = tokio::time::sleep_until(deadline) => break,
            }
        }
        call.timeout = deadline.saturating_duration_since(tokio::time::Instant::now());
        self.answer(call).await
    }

    fn visible(&self, account_id: i64, zone_id: &str) -> Result<bool, LinkError> {
        Ok(lock(&self.db)
            .query_row(
                "SELECT 1 FROM link_zones WHERE zone_id = ?1 AND (owner_id = ?2 OR zone_id IN
                    (SELECT zone_id FROM link_bindings WHERE account_id = ?2))",
                params![zone_id, account_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Whether a zone is connected now.
    pub fn online(&self, zone_id: &str) -> bool {
        lock(&self.live).contains_key(zone_id)
    }

    // --- for the WebSocket ---------------------------------------------------------------------

    /// A new zone connection, or None while [`MAX_UNREADY`] connections are open and not yet
    /// ready. The driver passes each text frame from the zone to [`ZoneSession::on_text`], sends
    /// everything that arrives on the receiver (waiting at each [`Out::Pause`]), closes the
    /// connection if it is not ready [`PRE_AUTH`] after it opened, and drops the session when the
    /// socket closes.
    pub fn session(self: &Arc<Self>) -> Option<(ZoneSession, mpsc::UnboundedReceiver<Out>)> {
        let mut n = self.unready.load(Ordering::Acquire);
        let taken = loop {
            if n >= MAX_UNREADY {
                break false;
            }
            match self
                .unready
                .compare_exchange_weak(n, n + 1, Ordering::AcqRel, Ordering::Acquire)
            {
                Ok(_) => break true,
                Err(now) => n = now,
            }
        };
        if !taken {
            tracing::warn!(target: "link", "{MAX_UNREADY} zone connections are waiting to be ready; refusing another");
            return None;
        }
        let (out, rx) = mpsc::unbounded_channel();
        Some((
            ZoneSession {
                link: self.clone(),
                conn: self.next_conn.fetch_add(1, Ordering::Relaxed),
                out,
                state: State::Hello,
                unready: true,
                bind_misses: 0,
                catch_up: None,
            },
            rx,
        ))
    }

    // --- arenas (zone-link 0.3.0) --------------------------------------------------------------

    /// Keeps one event of a zone's arena log, and what it says of the arena. An event the site
    /// already has (by `seq`) changes nothing. Then prunes the zone's oldest events and arenas
    /// past [`ARENA_EVENTS_KEPT`] and [`ARENAS_KEPT`].
    pub fn record_arena_event(
        &self,
        zone_id: &str,
        e: &ArenaEvent,
        record: Option<&ArenaRecord>,
    ) -> rusqlite::Result<()> {
        let now = self.clock.now();
        let (Ok(seq), Ok(at)) = (i64::try_from(e.seq), i64::try_from(e.at)) else {
            return Ok(()); // beyond what SQLite keeps; no zone gets there
        };
        let mut db = lock(&self.db);
        let tx = db.transaction()?;
        let change = e.change.as_ref().map(Value::to_string);
        // A reason with invisible characters is not shown: the event is kept without it.
        let reason = e.reason.as_deref().filter(|r| proto::is_shown(r));
        let added = tx.execute(
            "INSERT OR IGNORE INTO link_arena_events
                (zone_id, seq, at, arena, kind, owner, by_name, reason, received_at, change)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10
             WHERE EXISTS (SELECT 1 FROM link_zones WHERE zone_id = ?1)",
            params![
                zone_id, seq, at, e.arena, e.kind, e.owner, e.by, reason, now, change
            ],
        )?;
        if added == 0 {
            // A seq the site has: a repeat changes nothing, but a different event under it means
            // the zone's log started again, and the site keeps what it had.
            let same: Option<bool> = tx
                .query_row(
                    "SELECT at = ?3 AND arena = ?4 AND kind = ?5 AND owner = ?6
                            AND by_name IS ?7 AND reason IS ?8
                     FROM link_arena_events WHERE zone_id = ?1 AND seq = ?2",
                    params![zone_id, seq, at, e.arena, e.kind, e.owner, e.by, reason],
                    |r| r.get(0),
                )
                .optional()?;
            if same == Some(false) {
                tracing::warn!(
                    target: "link",
                    zone = zone_id,
                    seq,
                    "an arena event reuses a seq the site has with another event \
                     (has the zone's arena log been reset?); it is not kept"
                );
            }
        }
        if added == 1 {
            // The state each kind leaves the record in (spec "States"); `transferred` keeps it.
            let state = match e.kind.as_str() {
                "requested" => Some("requested"),
                "approved" | "created" | "revived" => Some("active"),
                "declined" => Some("declined"),
                "suspended" => Some("suspended"),
                "archived" => Some("archived"),
                _ => None,
            };
            // An arena first heard of through `transferred` (the site missed its earlier events)
            // is kept as `unknown` and listed nowhere until a later event says its state.
            tx.execute(
                "INSERT INTO link_arenas (zone_id, name, owner, state, pitch, created_at, changed_at)
                 VALUES (?1, ?2, ?3, coalesce(?4, 'unknown'), NULL,
                         CASE WHEN ?5 = 'created' THEN ?6 END, ?7)
                 ON CONFLICT (zone_id, name) DO UPDATE SET
                    owner = excluded.owner,
                    state = coalesce(?4, link_arenas.state),
                    -- A declined record frees its name: a new request is a new arena.
                    pitch = CASE WHEN ?5 = 'requested' AND link_arenas.state = 'declined'
                                 THEN NULL ELSE link_arenas.pitch END,
                    created_at = CASE WHEN ?5 = 'created' THEN ?6
                                      WHEN ?5 = 'requested' THEN NULL
                                      ELSE link_arenas.created_at END,
                    changed_at = ?7",
                // When it changed is the zone's time, but never later than the site's: the
                // directory sorts by it, and a zone must not pin its arenas to the top.
                params![zone_id, e.arena, e.owner, state, e.kind, at, at.min(now)],
            )?;
            // Its co-moderators (zone-link 0.10.0): a transfer removes them, a new request starts
            // a record without any, and a `comods` change adds or removes one.
            let comods_change = e
                .change
                .as_ref()
                .filter(|c| c.get("what").and_then(Value::as_str) == Some("comods"));
            if matches!(e.kind.as_str(), "transferred" | "requested") {
                tx.execute(
                    "UPDATE link_arenas SET comods = NULL WHERE zone_id = ?1 AND name = ?2",
                    params![zone_id, e.arena],
                )?;
            } else if let Some(c) = comods_change {
                let had: Option<String> = tx
                    .query_row(
                        "SELECT comods FROM link_arenas WHERE zone_id = ?1 AND name = ?2",
                        params![zone_id, e.arena],
                        |r| r.get(0),
                    )
                    .optional()?
                    .flatten();
                let mut list = comods_from(had.as_deref());
                if let Some(n) = c.get("removed").and_then(Value::as_str) {
                    list.retain(|m| m != n);
                }
                if let Some(n) = c.get("added").and_then(Value::as_str)
                    && !list.iter().any(|m| m == n)
                    && list.len() < proto::COMODS_MAX
                {
                    list.push(n.to_owned());
                }
                tx.execute(
                    "UPDATE link_arenas SET comods = ?3 WHERE zone_id = ?1 AND name = ?2",
                    params![zone_id, e.arena, comods_json(&list)],
                )?;
            }
            // Its privacy (zone-link 0.16.0): a new request starts a record open, and a `privacy`
            // change sets it. It is kept through every other event, transfers included (spec
            // "Controls"). `NULL` is open; the public lists leave out the rest.
            let privacy = e
                .change
                .as_ref()
                .filter(|c| c.get("what").and_then(Value::as_str) == Some("privacy"))
                .and_then(|c| c.get("privacy").and_then(Value::as_str))
                .filter(|p| ["open", "hidden", "invite"].contains(p));
            // An event caught up late (a gap filled after newer events came) must not undo a newer
            // request or privacy change the site already has.
            let newer = (e.kind == "requested" || privacy.is_some())
                && tx.query_row(
                    "SELECT EXISTS (SELECT 1 FROM link_arena_events
                        WHERE zone_id = ?1 AND arena = ?2 AND seq > ?3
                          AND (kind = 'requested'
                               OR (kind = 'changed' AND json_valid(change)
                                   AND json_extract(change, '$.what') = 'privacy')))",
                    params![zone_id, e.arena, seq],
                    |r| r.get::<_, bool>(0),
                )?;
            if (e.kind == "requested" || privacy.is_some()) && !newer {
                tx.execute(
                    "UPDATE link_arenas SET privacy = ?3 WHERE zone_id = ?1 AND name = ?2",
                    params![zone_id, e.arena, privacy.filter(|p| *p != "open")],
                )?;
            }
        }
        if let Some(r) = record {
            // The record as the zone sends it is the arena as it is now (zone-link 0.3.1), so it
            // is taken whole, the pitch included; an event caught up late may be older than it.
            tx.execute(
                "UPDATE link_arenas SET owner = ?3, state = ?4, pitch = ?5, comods = ?6
                 WHERE zone_id = ?1 AND name = ?2",
                // A pitch with invisible characters is not shown on the site's public pages.
                params![
                    zone_id,
                    r.name,
                    r.owner,
                    r.state,
                    proto::is_shown(&r.pitch).then_some(r.pitch.as_str()),
                    comods_json(&r.comods)
                ],
            )?;
        }
        tx.execute(
            "DELETE FROM link_arena_events WHERE zone_id = ?1 AND seq <=
                (SELECT seq FROM link_arena_events WHERE zone_id = ?1
                 ORDER BY seq DESC LIMIT 1 OFFSET ?2)",
            params![zone_id, ARENA_EVENTS_KEPT],
        )?;
        tx.execute(
            "DELETE FROM link_arenas WHERE zone_id = ?1 AND name IN
                (SELECT name FROM link_arenas WHERE zone_id = ?1
                 ORDER BY state = 'active' DESC, changed_at DESC, name LIMIT -1 OFFSET ?2)",
            params![zone_id, ARENAS_KEPT],
        )?;
        tx.commit()
    }

    /// Keeps each arena record in a relayed arena op's answer (`arena`, or the list `arenas`):
    /// its pitch, which events do not carry, and its owner and state, which are the zone's state
    /// after the op. The zone answers before it sends the op's events, so a record can come
    /// before the event that says the same thing; taking its state here keeps that event from
    /// undoing the pitch (a request after a decline). Records that are not well formed are
    /// skipped.
    pub fn note_arena_records(&self, zone_id: &str, answer: &Map<String, Value>) {
        if self.sends_records(zone_id) {
            // The zone's events carry the records themselves: nothing to piece together.
            return;
        }
        let one = answer.get("arena").into_iter();
        // `list_my_arenas` lists the arenas the player owns and, since zone-link 0.10.0, those
        // they help with as a co-moderator under `helping`.
        let many = ["arenas", "helping"]
            .into_iter()
            .filter_map(|k| answer.get(k).and_then(Value::as_array))
            .flatten();
        let now = self.clock.now();
        let db = lock(&self.db);
        for r in one.chain(many).take(RECORDS_NOTED) {
            let Some(r) = r.as_object() else { continue };
            let text = |k: &str| r.get(k).and_then(Value::as_str);
            let (Some(name), Some(owner), Some(state), Some(pitch)) =
                (text("name"), text("owner"), text("state"), text("pitch"))
            else {
                continue;
            };
            if !proto::is_requestable_name(name)
                || !proto::is_name(owner)
                || !["requested", "active", "declined", "suspended", "archived"].contains(&state)
                || !(1..=120).contains(&pitch.chars().count())
                || pitch.chars().any(char::is_control)
            {
                continue;
            }
            // A pitch with invisible characters is not shown; the rest of the record is kept.
            let pitch = proto::is_shown(pitch).then_some(pitch);
            // Co-moderators (zone-link 0.10.0) as the record lists them; a list that breaks the
            // spec's rules is left out, and the record is kept without it.
            let comods: Vec<String> = match r.get("comods").and_then(Value::as_array) {
                Some(l) if l.len() <= proto::COMODS_MAX => {
                    let names: Vec<String> = l
                        .iter()
                        .filter_map(Value::as_str)
                        .filter(|n| proto::is_name(n))
                        .map(str::to_ascii_lowercase)
                        .collect();
                    let unique = names
                        .iter()
                        .enumerate()
                        .all(|(i, n)| !names[..i].contains(n));
                    if names.len() == l.len() && unique {
                        names
                    } else {
                        Vec::new()
                    }
                }
                _ => Vec::new(),
            };
            let r = db.execute(
                "INSERT INTO link_arenas
                    (zone_id, name, owner, state, pitch, created_at, changed_at, comods)
                 SELECT ?1, ?2, ?3, ?4, ?5, NULL, ?6, ?7
                 WHERE EXISTS (SELECT 1 FROM link_zones WHERE zone_id = ?1)
                 ON CONFLICT (zone_id, name) DO UPDATE SET
                    owner = excluded.owner,
                    state = excluded.state,
                    pitch = excluded.pitch,
                    comods = excluded.comods,
                    created_at = CASE WHEN excluded.state = 'requested' THEN NULL
                                      ELSE link_arenas.created_at END",
                params![
                    zone_id,
                    name,
                    owner.to_ascii_lowercase(),
                    state,
                    pitch,
                    now,
                    comods_json(&comods)
                ],
            );
            if let Err(e) = r {
                tracing::warn!(target: "link", "storage: {e}");
            }
        }
    }

    /// Reads the zone's arena log after `after` with `arena_log` (`changed` events included), a
    /// page at a time until it is level, and keeps what it reads: for a gap the frames left
    /// (`changed` events the connection was not sent, a catch-up that stopped at
    /// [`CATCH_UP_MAX`]). It asks as the zone's first binding, since `arena_log` needs one; a
    /// zone with none is not read. One read at a time per zone; it runs on its own, and needs
    /// the Tokio runtime the connections run on (without one it does nothing).
    pub fn fill_arena_log(self: &Arc<Self>, zone_id: &str, after: u64) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let offers = lock(&self.live)
            .get(zone_id)
            .is_some_and(|l| l.ops.iter().any(|o| o == "arena_log"));
        if !offers || !lock(&self.filling).insert(zone_id.to_owned()) {
            return;
        }
        let (link, zone) = (self.clone(), zone_id.to_owned());
        runtime.spawn(async move {
            let read = link.read_arena_log(&zone, after).await;
            tracing::debug!(target: "link", zone = %zone, read, "arena log filled");
            lock(&link.filling).remove(&zone);
        });
    }

    /// Whether the site is reading the zone's arena log now (for tests).
    pub fn filling(&self, zone_id: &str) -> bool {
        lock(&self.filling).contains(zone_id)
    }

    async fn read_arena_log(&self, zone_id: &str, mut after: u64) -> usize {
        let mut with_changes = true;
        let mut read = 0;
        let mut pages = 0;
        while pages < FILL_PAGES {
            let binding: Option<String> = lock(&self.db)
                .query_row(
                    "SELECT binding_id FROM link_bindings WHERE zone_id = ?1
                     ORDER BY bound_at, binding_id LIMIT 1",
                    params![zone_id],
                    |r| r.get(0),
                )
                .optional()
                .unwrap_or(None);
            let Some(binding) = binding else {
                return read;
            };
            let mut args = Map::new();
            args.insert("after".into(), after.into());
            if with_changes {
                args.insert("with_changes".into(), true.into());
            }
            let answer = match self.send_on(zone_id, binding, "arena_log", args) {
                Ok(call) => self.answer(call).await,
                Err(e) => Err(e),
            };
            let ok = match answer {
                Ok(ok) => ok,
                // A zone before 0.4.0 may not take `with_changes`; it has no changes to give.
                Err(LinkError::Zone(z)) if with_changes && z.code == "bad_request" => {
                    with_changes = false;
                    continue;
                }
                Err(e) => {
                    tracing::debug!(target: "link", zone = zone_id, "reading the arena log: {e:?}");
                    return read;
                }
            };
            pages += 1;
            let events = ok.get("events").and_then(Value::as_array);
            let events = events.map_or(&[][..], Vec::as_slice);
            for v in events {
                let Some(e) = v.as_object().and_then(proto::arena_event) else {
                    tracing::warn!(target: "link", zone = zone_id, "arena_log gave an event that is not one; stopping");
                    return read;
                };
                if e.seq <= after {
                    tracing::warn!(target: "link", zone = zone_id, "arena_log went backwards; stopping");
                    return read;
                }
                after = e.seq;
                if let Err(err) = self.record_arena_event(zone_id, &e, None) {
                    tracing::warn!(target: "link", "storage: {err}");
                    return read;
                }
                read += 1;
            }
            if events.len() < ZONE_LOG_PAGE {
                return read;
            }
        }
        read
    }

    /// Whether the account owns an arena that is `requested` or `active` in a linked zone, by
    /// one of its bindings there, as the zone's arena log says.
    pub fn owns_arena(&self, account_id: i64) -> rusqlite::Result<bool> {
        Ok(lock(&self.db)
            .query_row(
                "SELECT 1 FROM link_bindings b
                 JOIN link_arenas a ON a.zone_id = b.zone_id AND a.owner = b.name_key
                 WHERE b.account_id = ?1 AND a.state IN ('requested', 'active') LIMIT 1",
                params![account_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Whether the zone's connection now sends records with its arena events (zone-link 0.3.1),
    /// which makes [`Link::note_arena_records`] unneeded.
    pub fn sends_records(&self, zone_id: &str) -> bool {
        lock(&self.live)
            .get(zone_id)
            .is_some_and(|l| l.sends_records)
    }

    /// The highest `seq` of the zone's arena log the site has, 0 for none: `ready`'s
    /// `arena_after`.
    pub fn last_arena_seq(&self, zone_id: &str) -> u64 {
        lock(&self.db)
            .query_row(
                "SELECT coalesce(max(seq), 0) FROM link_arena_events WHERE zone_id = ?1",
                params![zone_id],
                |r| r.get::<_, i64>(0),
            )
            .map(i64::unsigned_abs)
            .unwrap_or_else(|e| {
                tracing::warn!(target: "link", "storage: {e}");
                0
            })
    }

    /// Whether `zone_id` is a linked zone.
    pub fn is_linked(&self, zone_id: &str) -> Result<bool, LinkError> {
        Ok(lock(&self.db)
            .query_row(
                "SELECT 1 FROM link_zones WHERE zone_id = ?1",
                params![zone_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Keeps what a relayed answer of the zone said of itself, for the public directory: the
    /// name and (zone-link 0.7.0) `play_url` from `zone_info`, the players of its owned arenas
    /// from `list_arenas`. Anything else,
    /// or anything malformed, is left alone. It never fails the answer: storage errors are logged.
    pub fn note_zone_answer(&self, zone_id: &str, op: &str, ok: &Map<String, Value>) {
        let res = match op {
            "zone_info" => self.note_zone_name(zone_id, ok),
            "list_arenas" => self.note_players(zone_id, ok),
            _ => Ok(()),
        };
        if let Err(e) = res {
            tracing::warn!(target: "link", "storage: {e}");
        }
    }

    fn note_zone_name(&self, zone_id: &str, ok: &Map<String, Value>) -> rusqlite::Result<()> {
        let Some(name) = ok.get("name").and_then(Value::as_str) else {
            return Ok(());
        };
        let name = name.trim();
        let name =
            (!name.is_empty() && name.chars().count() <= ZONE_NAME_MAX && proto::is_shown(name))
                .then_some(name);
        // Where its players play from a web page: kept only when valid by zone-link 0.7.0's rules,
        // and cleared when the zone leaves it out or sends one that breaks them.
        let play_url = ok
            .get("play_url")
            .and_then(Value::as_str)
            .filter(|u| proto::is_play_url(u));
        lock(&self.db).execute(
            "UPDATE link_zones SET zone_name = ?2, play_url = ?3 WHERE zone_id = ?1",
            params![zone_id, name, play_url],
        )?;
        Ok(())
    }

    fn note_players(&self, zone_id: &str, ok: &Map<String, Value>) -> rusqlite::Result<()> {
        let Some(list) = ok.get("arenas").and_then(Value::as_array) else {
            return Ok(());
        };
        let now = self.clock.now();
        let mut db = lock(&self.db);
        let tx = db.transaction()?;
        tx.execute(
            "DELETE FROM link_arena_players WHERE zone_id = ?1",
            params![zone_id],
        )?;
        for a in list.iter().take(PLAYERS_KEPT) {
            let (Some(name), Some(players)) = (
                a.get("name").and_then(Value::as_str),
                a.get("players").and_then(Value::as_u64),
            ) else {
                continue;
            };
            let Ok(players) = i64::try_from(players.min(u64::from(u16::MAX))) else {
                continue;
            };
            // Only arenas the site lists: owned ones it has a record of.
            tx.execute(
                "INSERT OR REPLACE INTO link_arena_players (zone_id, name, players, seen_at)
                 SELECT ?1, ?2, ?3, ?4 WHERE EXISTS
                    (SELECT 1 FROM link_arenas WHERE zone_id = ?1 AND name = ?2)",
                params![zone_id, name.to_ascii_lowercase(), players, now],
            )?;
        }
        tx.commit()
    }

    /// The public arena directory: active owned arenas of every linked zone, most recently
    /// changed first, a page at a time; and the cursor of the next page, if there is one. Hidden
    /// and invite-only arenas are left out (zone-link 0.16.0), except that a lookup by exact name
    /// finds a hidden one (anyone who knows its name may enter it), and a signed-in viewer
    /// ([`DirectoryQuery::viewer`]) sees its own.
    pub fn directory(
        &self,
        q: &DirectoryQuery,
    ) -> Result<(Vec<DirectoryEntry>, Option<String>), LinkError> {
        let limit = q.limit.clamp(1, DIRECTORY_PAGE_MAX);
        let fresh = self.clock.now() - PLAYERS_FRESH;
        let search = q.q.as_deref().map(str::to_ascii_lowercase);
        let exact = q.name.as_deref().map(str::to_ascii_lowercase);
        let owner = q.owner.as_deref().map(|o| o.trim().to_ascii_lowercase());
        let (ac, az, an) = match &q.after {
            Some(c) => (
                Some(c.changed_at),
                Some(c.zone_id.as_str()),
                Some(c.name.as_str()),
            ),
            None => (None, None, None),
        };
        // Two statements, so that with a cursor the page is a seek on `link_arenas_directory`
        // rather than a scan with a filter that `?3 IS NULL OR ...` would leave.
        const SELECT: &str = "SELECT a.zone_id, z.zone_name, a.name, a.owner, a.pitch,
                    a.created_at, a.changed_at, CASE WHEN p.seen_at >= ?7 THEN p.players END,
                    z.play_url
             FROM link_arenas a
             JOIN link_zones z ON z.zone_id = a.zone_id
             LEFT JOIN link_arena_players p ON p.zone_id = a.zone_id AND p.name = a.name
             WHERE a.state = 'active'
               AND (?1 IS NULL OR a.zone_id = ?1)
               AND (?2 IS NULL OR instr(lower(a.name), ?2) > 0
                    OR instr(lower(coalesce(a.pitch, '')), ?2) > 0)
               AND (?8 IS NULL OR lower(a.name) = ?8)
               AND (?10 IS NULL OR (lower(a.owner) = ?10 AND EXISTS (
                    SELECT 1 FROM link_bindings ob
                    JOIN pilot_names n ON n.account_id = ob.account_id AND n.released_at IS NULL
                    WHERE ob.zone_id = a.zone_id AND ob.name_key = ?10 AND n.name_key = ?10)))
               AND (a.privacy IS NULL OR (?8 IS NOT NULL AND a.privacy = 'hidden')
                    OR (?9 IS NOT NULL AND EXISTS (
                        SELECT 1 FROM link_bindings b
                        WHERE b.account_id = ?9 AND b.zone_id = a.zone_id
                          AND (b.name_key = a.owner
                               OR (json_valid(a.comods) AND EXISTS (
                                   SELECT 1 FROM json_each(a.comods) c
                                   WHERE c.value = b.name_key))))))";
        const ORDER: &str = " ORDER BY a.changed_at DESC, a.zone_id DESC, a.name DESC LIMIT ?6";
        let sql = if q.after.is_some() {
            format!("{SELECT} AND (a.changed_at, a.zone_id, a.name) < (?3, ?4, ?5){ORDER}")
        } else {
            // ?3–?5 are unused here; SQLite allows that.
            format!("{SELECT} AND ?3 IS NULL AND ?4 IS NULL AND ?5 IS NULL{ORDER}")
        };
        let db = lock(&self.db);
        let mut st = db.prepare_cached(&sql)?;
        let mut rows = st
            .query_map(
                params![
                    q.zone,
                    search,
                    ac,
                    az,
                    an,
                    i64::try_from(limit + 1).unwrap_or(i64::MAX),
                    fresh,
                    exact,
                    q.viewer,
                    owner
                ],
                |r| {
                    let arena: String = r.get(2)?;
                    let play_url: Option<String> = r.get(8)?;
                    Ok(DirectoryEntry {
                        zone: DirectoryZone {
                            id: r.get(0)?,
                            name: r.get(1)?,
                        },
                        join: play_url
                            .filter(|u| proto::is_play_url(u))
                            .map(|u| proto::join_link(&u, &arena)),
                        arena,
                        owner: r.get(3)?,
                        pitch: r.get(4)?,
                        created_at: r.get(5)?,
                        changed_at: r.get(6)?,
                        players: r.get(7)?,
                    })
                },
            )?
            .collect::<Result<Vec<_>, _>>()?;
        let next = (rows.len() > limit).then(|| {
            rows.truncate(limit);
            rows.last().map(DirectoryCursor::text)
        });
        Ok((rows, next.flatten()))
    }

    /// A linked zone's active owned arenas that are open (not hidden or invite only), by name;
    /// `None` for a zone that is not linked.
    pub fn public_arenas(&self, zone_id: &str) -> Result<Option<Vec<PublicArena>>, LinkError> {
        if !self.is_linked(zone_id)? {
            return Ok(None);
        }
        let db = lock(&self.db);
        let mut q = db.prepare(
            "SELECT name, owner, pitch, created_at, comods FROM link_arenas
             WHERE zone_id = ?1 AND state = 'active' AND privacy IS NULL ORDER BY name",
        )?;
        let rows = q
            .query_map(params![zone_id], |r| {
                Ok(PublicArena {
                    name: r.get(0)?,
                    owner: r.get(1)?,
                    pitch: r.get(2)?,
                    created: r.get(3)?,
                    comods: comods_from(r.get::<_, Option<String>>(4)?.as_deref()),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Some(rows))
    }

    /// A linked zone's arena log as the site has it: the events with `seq` above `after` (of
    /// `arena` only, if given), oldest first, at most [`ARENA_LOG_PAGE`]; `None` for a zone that
    /// is not linked.
    pub fn public_arena_log(
        &self,
        zone_id: &str,
        arena: Option<&str>,
        after: u64,
    ) -> Result<Option<Vec<ArenaEvent>>, LinkError> {
        if !self.is_linked(zone_id)? {
            return Ok(None);
        }
        let after = i64::try_from(after).unwrap_or(i64::MAX);
        let db = lock(&self.db);
        let mut q = db.prepare(
            "SELECT seq, at, arena, kind, owner, by_name, reason, change FROM link_arena_events
             WHERE zone_id = ?1 AND seq > ?2 AND (?3 IS NULL OR arena = ?3)
             ORDER BY seq LIMIT ?4",
        )?;
        let rows = q
            .query_map(params![zone_id, after, arena, ARENA_LOG_PAGE], |r| {
                Ok(ArenaEvent {
                    seq: r.get::<_, i64>(0)?.unsigned_abs(),
                    at: r.get::<_, i64>(1)?.unsigned_abs(),
                    arena: r.get(2)?,
                    kind: r.get(3)?,
                    owner: r.get(4)?,
                    by: r.get(5)?,
                    // Also for events kept before reasons were checked when stored.
                    reason: r
                        .get::<_, Option<String>>(6)?
                        .filter(|t| proto::is_shown(t)),
                    change: r
                        .get::<_, Option<String>>(7)?
                        .and_then(|c| serde_json::from_str(&c).ok()),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Some(rows))
    }

    /// Removes link codes that have expired; how many.
    pub fn tidy(&self) -> rusqlite::Result<usize> {
        let now = self.clock.now();
        let n = lock(&self.db).execute(
            "DELETE FROM link_codes WHERE expires_at <= ?1",
            params![now],
        )?;
        lock(&self.bind_misses).retain(|_, (start, _)| *start + BIND_WINDOW > now);
        Ok(n)
    }

    /// Whether the counter `key` has reached `limit` in the current window.
    fn barred(&self, key: &str, limit: u32) -> bool {
        let now = self.clock.now();
        lock(&self.bind_misses)
            .get(key)
            .is_some_and(|&(start, n)| start + BIND_WINDOW > now && n >= limit)
    }

    /// Counts a wrong bind code against the counter `key`; the count in this window.
    fn missed(&self, key: &str) -> u32 {
        let now = self.clock.now();
        let mut m = lock(&self.bind_misses);
        let e = m.entry(key.to_owned()).or_insert((now, 0));
        if e.0 + BIND_WINDOW <= now {
            *e = (now, 0);
        }
        e.1 += 1;
        e.1
    }

    /// Uses up a code of `kind`: the account it was for, or the error to send.
    fn take_code(&self, code: &str, kind: CodeKind) -> Result<i64, ErrorObj> {
        let row: Option<(i64, i64)> = lock(&self.db)
            .query_row(
                "DELETE FROM link_codes WHERE hash = ?1 AND kind = ?2
                 RETURNING account_id, expires_at",
                params![&code_hash(code)[..], kind.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| {
                tracing::error!(target: "link", "storage: {e}");
                ErrorObj::new("unknown_code", "The site could not check the code.")
            })?;
        match row {
            None => Err(ErrorObj::new(
                "unknown_code",
                "That code is not one the site gave out.",
            )),
            Some((_, expires_at)) if expires_at <= self.clock.now() => Err(ErrorObj::new(
                "expired_code",
                "That code has expired. Ask the site for a new one.",
            )),
            Some((account_id, _)) => Ok(account_id),
        }
    }

    /// Records (or moves to `account_id`) the binding for `name` in `zone_id`.
    ///
    /// The name is the zone's claim: the site cannot check who a zone's player is. A binding
    /// already there for the same name (in any case) is replaced, whichever account had it, so a
    /// zone decides which of its players a binding stands for. That is why a bind needs a code
    /// from the account it binds to, and why failed codes are limited.
    fn bind(&self, zone_id: &str, account_id: i64, name: &str) -> Option<String> {
        let id = new_id('b')?;
        let now = self.clock.now();
        let db = lock(&self.db);
        let done = db
            .execute(
                "DELETE FROM link_bindings WHERE zone_id = ?1 AND name_key = ?2",
                params![zone_id, name.to_ascii_lowercase()],
            )
            .and_then(|_| {
                db.execute(
                    "INSERT INTO link_bindings
                        (binding_id, zone_id, account_id, zone_name, name_key, bound_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        id,
                        zone_id,
                        account_id,
                        name,
                        name.to_ascii_lowercase(),
                        now
                    ],
                )
            });
        match done {
            Ok(_) => {
                tracing::info!(target: "link", zone = zone_id, account = account_id, "bound {name}");
                Some(id)
            }
            Err(e) => {
                tracing::error!(target: "link", "storage: {e}");
                None
            }
        }
    }

    fn go_live(&self, zone_id: &str, conn: u64, out: &mpsc::UnboundedSender<Out>, hello: &Hello) {
        let old = lock(&self.live).insert(
            zone_id.to_owned(),
            Live {
                conn,
                out: out.clone(),
                pending: HashMap::new(),
                ops: hello.ops.clone(),
                scopes: hello.scopes.clone(),
                next_req: 0,
                sends_records: false,
            },
        );
        if let Some(old) = old {
            // The zone dialled again while its old connection lingered: the new one wins.
            let _ = old.out.send(Out::Close);
        }
        let software = format!("{} {}", hello.software.name, hello.software.version);
        if let Err(e) = lock(&self.db).execute(
            "UPDATE link_zones SET software = ?2, seen_at = ?3 WHERE zone_id = ?1",
            params![zone_id, software, self.clock.now()],
        ) {
            tracing::warn!(target: "link", "storage: {e}");
        }
        tracing::info!(target: "link", zone = zone_id, %software, "zone connected");
    }
}

#[derive(Debug, Clone)]
struct Hello {
    software: Software,
    ops: Vec<String>,
    scopes: Vec<String>,
}

enum State {
    Hello,
    Auth {
        zone_id: String,
        nonce: String,
        hello: Hello,
    },
    Ready {
        zone_id: String,
    },
    Closed,
}

/// One zone's WebSocket connection, from its `hello` to its close.
pub struct ZoneSession {
    link: Arc<Link>,
    conn: u64,
    out: mpsc::UnboundedSender<Out>,
    state: State,
    /// Whether this connection still counts against [`MAX_UNREADY`].
    unready: bool,
    /// Failed bind codes on this connection.
    bind_misses: u32,
    /// The `arena_after` this connection's `ready` sent, and how many caught-up frames (`seq`
    /// above it) have come since; `None` once [`CATCH_UP_MAX`] came, or with no `ready`.
    catch_up: Option<(u64, usize)>,
}

impl ZoneSession {
    /// Stops counting this connection against [`MAX_UNREADY`] (it is ready, or gone).
    fn release_unready(&mut self) {
        if std::mem::take(&mut self.unready) {
            self.link.unready.fetch_sub(1, Ordering::AcqRel);
        }
    }

    fn send(&self, f: &Frame) {
        let _ = self.out.send(Out::Text(f.to_text()));
    }

    fn refuse(&mut self, code: &str, message: &str) -> bool {
        self.send(&Frame::Error {
            error: ErrorObj::new(code, message),
        });
        self.close()
    }

    fn close(&mut self) -> bool {
        let _ = self.out.send(Out::Close);
        self.state = State::Closed;
        false
    }

    /// The zone id, once the zone has proved itself.
    pub fn zone_id(&self) -> Option<&str> {
        match &self.state {
            State::Ready { zone_id } => Some(zone_id),
            _ => None,
        }
    }

    /// Handles one text frame from the zone. False when the connection is to close (the frames
    /// to send before closing, and [`Out::Close`], are already queued).
    pub fn on_text(&mut self, text: &str) -> bool {
        let frame = match proto::parse_frame(text, proto::MAX_FRAME) {
            Ok(f) => f,
            // A type this version doesn't know is ignored, as the spec says.
            Err(proto::FrameError::UnknownType) => return true,
            Err(e) => {
                tracing::debug!(target: "link", "a {} frame from a zone; closing", e.code());
                return self.close();
            }
        };
        match std::mem::replace(&mut self.state, State::Closed) {
            State::Hello => self.on_hello(frame),
            State::Auth {
                zone_id,
                nonce,
                hello,
            } => self.on_auth(frame, zone_id, nonce, hello),
            State::Ready { zone_id } => {
                self.state = State::Ready {
                    zone_id: zone_id.clone(),
                };
                self.on_ready(frame, &zone_id)
            }
            State::Closed => false,
        }
    }

    fn on_hello(&mut self, frame: Frame) -> bool {
        let Frame::Hello {
            protocol,
            software,
            ops,
            scopes,
            zone_id,
            claim,
        } = frame
        else {
            return self.close();
        };
        if protocol != proto::PROTOCOL {
            return self.refuse(
                "unsupported_protocol",
                "This site speaks zone-link protocol 1.",
            );
        }
        let hello = Hello {
            software,
            ops,
            scopes,
        };
        if let Some(zone_id) = zone_id {
            let Some(nonce) = random::<32>().map(|b| proto::hex(&b)) else {
                return self.close();
            };
            self.send(&Frame::Challenge {
                nonce: nonce.clone(),
            });
            self.state = State::Auth {
                zone_id,
                nonce,
                hello,
            };
            return true;
        }
        let Some(claim) = claim else {
            return self.close();
        };
        let account_id = match self.link.take_code(&claim.code, CodeKind::Claim) {
            Ok(a) => a,
            Err(e) => {
                self.send(&Frame::Error { error: e });
                return self.close();
            }
        };
        let (Some(zone_id), Some(secret)) = (new_id('z'), random::<32>()) else {
            return self.refuse("internal", "The site could not link the zone.");
        };
        let Some(sealed) = self.link.key.seal(&zone_id, &secret) else {
            return self.refuse("internal", "The site could not link the zone.");
        };
        let stored = lock(&self.link.db).execute(
            "INSERT INTO link_zones (zone_id, owner_id, secret, linked_at) VALUES (?1, ?2, ?3, ?4)",
            params![zone_id, account_id, sealed, self.link.clock.now()],
        );
        if let Err(e) = stored {
            tracing::error!(target: "link", "storage: {e}");
            return self.refuse("internal", "The site could not link the zone.");
        }
        tracing::info!(target: "link", zone = %zone_id, account = account_id, "zone linked");
        let binding = claim
            .name
            .as_deref()
            .and_then(|name| self.link.bind(&zone_id, account_id, name));
        self.send(&Frame::Welcome {
            zone_id: zone_id.clone(),
            secret: proto::hex(&secret),
            binding,
        });
        self.link.go_live(&zone_id, self.conn, &self.out, &hello);
        // A `welcome` asks for nothing, so this connection is sent no `changed` events: read
        // the log, changes and all, once the zone is live (and again at each gap, below).
        let after = self.link.last_arena_seq(&zone_id);
        self.link.fill_arena_log(&zone_id, after);
        self.state = State::Ready { zone_id };
        self.release_unready();
        true
    }

    fn on_auth(&mut self, frame: Frame, zone_id: String, nonce: String, hello: Hello) -> bool {
        let Frame::Auth { proof } = frame else {
            return self.close();
        };
        let sealed: Option<Vec<u8>> = lock(&self.link.db)
            .query_row(
                "SELECT secret FROM link_zones WHERE zone_id = ?1",
                params![zone_id],
                |r| r.get(0),
            )
            .optional()
            .unwrap_or_else(|e| {
                tracing::error!(target: "link", "storage: {e}");
                None
            });
        let secret = sealed.and_then(|s| {
            let opened = self.link.key.open(&zone_id, &s);
            if opened.is_none() {
                tracing::error!(
                    target: "link",
                    zone = %zone_id,
                    "a zone secret did not open: is SITE_LINK_KEY the key it was sealed with?"
                );
            }
            opened
        });
        let right = secret.is_some_and(|s| {
            same(
                proto::auth_proof(&s, &zone_id, &nonce).as_bytes(),
                proof.as_bytes(),
            )
        });
        if !right {
            tracing::info!(target: "link", zone = %zone_id, "a zone's proof was refused");
            return self.refuse(
                "unauthorized",
                "This site does not know this zone, or its secret is wrong. Link it again.",
            );
        }
        // Catch up on the arena log from the newest event the site has, and ask for `changed`
        // events (zone-link 0.3.1 and 0.4.0; a zone that knows neither ignores both).
        let arena_after = self.link.last_arena_seq(&zone_id);
        self.send(&Frame::Ready {
            zone_id: zone_id.clone(),
            arena_after: Some(arena_after),
            arena_changes: Some(true),
        });
        self.link.go_live(&zone_id, self.conn, &self.out, &hello);
        self.catch_up = Some((arena_after, 0));
        self.state = State::Ready { zone_id };
        self.release_unready();
        true
    }

    fn on_ready(&mut self, frame: Frame, zone_id: &str) -> bool {
        match frame {
            Frame::Bind {
                reference,
                code,
                name,
            } => {
                // The counters: the zone's, and its player's (by name, as the site matches it).
                // The frame parser already refused a name over proto::NAME_MAX characters; this
                // says so where the name becomes a key, so the map's keys stay bounded.
                if !proto::is_name(&name) {
                    return self.close();
                }
                let player = format!("{zone_id}\n{}", name.to_ascii_lowercase());
                if self.link.barred(zone_id, BIND_TRIES_PER_ZONE) {
                    let _ = self.out.send(Out::Pause(BIND_FAIL_PAUSE));
                    self.send(&Frame::BindFailed {
                        reference,
                        error: ErrorObj::new(
                            "too_many_tries",
                            "This zone sent too many wrong codes. Try again in an hour.",
                        ),
                    });
                    return self.close();
                }
                if self.link.barred(&player, BIND_TRIES_PER_NAME) {
                    let _ = self.out.send(Out::Pause(BIND_FAIL_PAUSE));
                    self.send(&Frame::BindFailed {
                        reference,
                        error: ErrorObj::new(
                            "too_many_tries",
                            "You typed too many wrong codes. Try again in an hour.",
                        ),
                    });
                    return true;
                }
                let answer = match self.link.take_code(&code, CodeKind::Bind) {
                    // A code that was real but ran out is not a guess: not counted.
                    Err(error) if error.code == "expired_code" => {
                        Frame::BindFailed { reference, error }
                    }
                    Err(error) => {
                        self.bind_misses += 1;
                        self.link.missed(&player);
                        if self.link.missed(zone_id) == BIND_TRIES_PER_ZONE {
                            tracing::warn!(target: "link", zone = zone_id, "a zone sent {BIND_TRIES_PER_ZONE} wrong bind codes; its binds are refused for now");
                        }
                        let _ = self.out.send(Out::Pause(BIND_FAIL_PAUSE));
                        self.send(&Frame::BindFailed { reference, error });
                        if self.bind_misses >= BIND_TRIES_PER_CONNECTION {
                            tracing::info!(target: "link", zone = zone_id, "{BIND_TRIES_PER_CONNECTION} wrong bind codes on one connection; closing it");
                            return self.close();
                        }
                        return true;
                    }
                    Ok(account_id) => match self.link.bind(zone_id, account_id, &name) {
                        Some(binding) => Frame::Bound { reference, binding },
                        None => Frame::BindFailed {
                            reference,
                            error: ErrorObj::new("internal", "The site could not bind you."),
                        },
                    },
                };
                self.send(&answer);
                true
            }
            Frame::Unbind { binding } => {
                if let Err(e) = lock(&self.link.db).execute(
                    "DELETE FROM link_bindings WHERE binding_id = ?1 AND zone_id = ?2",
                    params![binding, zone_id],
                ) {
                    tracing::warn!(target: "link", "storage: {e}");
                }
                true
            }
            Frame::Unlink => {
                let gone = lock(&self.link.db).execute(
                    "DELETE FROM link_zones WHERE zone_id = ?1",
                    params![zone_id],
                );
                if let Err(e) = gone {
                    tracing::warn!(target: "link", "storage: {e}");
                }
                tracing::info!(target: "link", zone = zone_id, "zone unlinked by its operator");
                self.close()
            }
            Frame::Res { id, ok, error } => {
                let waiting = lock(&self.link.live)
                    .get_mut(zone_id)
                    .filter(|l| l.conn == self.conn)
                    .and_then(|l| l.pending.remove(&id));
                if let Some(w) = waiting {
                    let _ = w.answer.send(match (ok, error) {
                        (Some(ok), _) => Ok(ok),
                        (None, Some(e)) => Err(e),
                        (None, None) => Err(ErrorObj::new("internal", "")),
                    });
                    // `w.progress` drops here: the stages end with the answer.
                }
                true
            }
            Frame::ArenaEvent { event, record } => {
                // The frame parser checked every member.
                let Some(e) = proto::arena_event(&event) else {
                    return true;
                };
                let record = record.and_then(|r| proto::arena_record(&r, &e.arena));
                if record.is_some()
                    && let Some(l) = lock(&self.link.live)
                        .get_mut(zone_id)
                        .filter(|l| l.conn == self.conn)
                {
                    l.sends_records = true;
                }
                let before = self.link.last_arena_seq(zone_id);
                if let Err(err) = self.link.record_arena_event(zone_id, &e, record.as_ref()) {
                    tracing::warn!(target: "link", "storage: {err}");
                }
                // A gap before this event (events this connection was not sent), or a catch-up
                // that sent all it may and so may have stopped short: read the log to be level.
                let mut fill = (e.seq > before + 1).then_some(before);
                if let Some((after, n)) = &mut self.catch_up
                    && e.seq > *after
                {
                    *n += 1;
                    if *n >= CATCH_UP_MAX {
                        self.catch_up = None;
                        fill = fill.or(Some(self.link.last_arena_seq(zone_id)));
                    }
                }
                if let Some(after) = fill {
                    self.link.fill_arena_log(zone_id, after);
                }
                true
            }
            Frame::Progress { id, stage } => {
                // A stage for a request this connection has in flight, later than the last one
                // passed on; any other is ignored, as a site ignores a frame it does not know.
                let at = proto::STAGES.iter().position(|s| *s == stage);
                let mut live = lock(&self.link.live);
                if let (Some(at), Some(w)) = (
                    at,
                    live.get_mut(zone_id)
                        .filter(|l| l.conn == self.conn)
                        .and_then(|l| l.pending.get_mut(&id)),
                ) && w.stage.is_none_or(|last| at > last)
                    && let Some(tx) = &w.progress
                {
                    w.stage = Some(at);
                    let _ = tx.try_send(stage);
                }
                true
            }
            // Frames a zone does not send.
            _ => self.close(),
        }
    }
}

impl Drop for ZoneSession {
    fn drop(&mut self) {
        self.release_unready();
        let Ok(mut live) = self.link.live.lock() else {
            return;
        };
        let mine = live
            .iter()
            .find(|(_, l)| l.conn == self.conn)
            .map(|(z, _)| z.clone());
        if let Some(z) = mine {
            // Dropping the pending senders tells every waiting request the zone went away.
            live.remove(&z);
            tracing::info!(target: "link", zone = %z, "zone disconnected");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_eight_crockford_characters_in_normal_form() {
        for _ in 0..50 {
            let c = new_code_text().expect("code");
            assert_eq!(proto::normalize_code(&c).as_deref(), Some(c.as_str()));
        }
        assert!(same(b"abc", b"abc") && !same(b"abc", b"abd") && !same(b"ab", b"abc"));
    }

    #[test]
    fn tidy_forgets_bind_counters_whose_window_has_passed() {
        let dir = std::env::temp_dir().join(format!("site-link-tidy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("site.db");
        drop(site_accounts::store::Store::open(&path).expect("schema"));
        let clock = Arc::new(site_accounts::ManualClock::at(1_800_000_000));
        let link = Link::open(&path, LinkKey::from_bytes([1; 32]), clock.clone()).expect("link");
        link.missed("z1");
        link.missed("z1\nnova");
        clock.advance(BIND_WINDOW / 2);
        link.missed("z2\nvega");
        link.tidy().expect("tidy");
        assert_eq!(
            lock(&link.bind_misses).len(),
            3,
            "all still in their window"
        );
        clock.advance(BIND_WINDOW / 2);
        link.tidy().expect("tidy");
        let left: Vec<String> = lock(&link.bind_misses).keys().cloned().collect();
        assert_eq!(
            left,
            ["z2\nvega"],
            "per-zone and per-name counters past their window go"
        );
        clock.advance(BIND_WINDOW);
        link.tidy().expect("tidy");
        assert!(lock(&link.bind_misses).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
