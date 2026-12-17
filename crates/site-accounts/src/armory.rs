//! The Armory: what an account keeps on the site for itself. Nothing in it is public.
//!
//! This version keeps **game modes**: a mode is a `foundation.mode/1` JSON object, the shape the
//! site's game mode wizard makes when it saves:
//!
//! ```json
//! {
//!   "format": "foundation.mode/1",
//!   "name": "Fast duel",
//!   "made_by": "Nova",
//!   "feature": { "id": "foundation.duel", "version": "0.2.0" },
//!   "settings": { "rounds": 3, "sudden_death": true },
//!   "placed": { "map_sha256": "…64 hex…", "settings": { "arena_box": [10, 10, 40, 40] } },
//!   "graphics": { "flag": { "from": "mine", "id": "…16 base64url…", "name": "Gold flag" } }
//! }
//! ```
//!
//! - `name`: 1 to [`ITEM_NAME_MAX`] characters, no control characters; kept trimmed.
//! - `made_by`: one of the account's own pilot names (any case; kept as the account spells it).
//! - `feature`: the feature the mode configures, by the `feature-bundle` spec's id and version
//!   rules. It need not be in the Hub's catalogue: zones also offer their operator's own modules.
//! - `settings`: the owner settings that differ from the feature's defaults. Each key is 1 to 64
//!   printable ASCII characters with no space; each value a string, a number, `true` or `false`,
//!   or a list of numbers or of lists of numbers (a region, a path). The zone checks every value
//!   again when the mode is installed, as it does for any owner install.
//! - `placed` (optional): map-bound settings, with the SHA-256 of the map they were placed on, so
//!   the wizard can tell whether they fit another arena's map.
//! - `graphics` (optional): the owner's pick for each graphics slot the mode's bundle has (the
//!   site's slot table says which), by slot id: `{"from": "stock"}` (the slot's stock picture or
//!   the game's own), or `{"from": "mine" | "foundry", "id", "name"?}` (a file in the owner's
//!   Armory, or a Foundry share). At most [`GRAPHICS_MAX`] slots. Whether the file exists, fits
//!   the slot, or is the applier's to use is checked when the mode is applied, not here.
//!
//! Anything else in the object, or a body over [`MODE_MAX_BYTES`], is refused. An account keeps
//! at most [`MODES_PER_ACCOUNT`] modes; replacing one is not keeping a new one.
//!
//! It also keeps **files**: maps, tilesets, graphics, banners, map objects and level files
//! (`.lvz`) ([`Kind::is_file`]). The site service checks a file's bytes and writes it; this
//! keeps the item and the file's record ([`Accounts::save_file`]). Bytes are kept once: every
//! item and shared snapshot of the same bytes names the same file. An account keeps at most
//! [`FILES_PER_ACCOUNT`] file items of at most [`FILE_BYTES_PER_ACCOUNT`] bytes together.
//!
//! A file may carry a **credit** ([`Credit`]): how it was made (by hand from a picture, by a
//! procedural generator, or by an image or 3D model service, with the prompt it was given). The
//! credit goes with the item into shared snapshots and kept copies, so whoever uses it can see
//! where it came from. Whether a service's output may be shared at all is the site's call
//! ([`Accounts::set_share_blocked`]).

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use crate::error::Error;
use crate::store::ArmoryRow;
use crate::{Accounts, PilotName, rules, secret};

/// The format a game mode says it is.
pub const MODE_FORMAT: &str = "foundation.mode/1";
/// The most a game mode's JSON may be, in bytes.
pub const MODE_MAX_BYTES: usize = 16 * 1024;
/// The most game modes one account keeps.
pub const MODES_PER_ACCOUNT: i64 = 100;
/// The most file items (maps, tilesets, graphics, banners) one account keeps.
pub const FILES_PER_ACCOUNT: i64 = 300;
/// The most bytes one account's file items may hold together.
pub const FILE_BYTES_PER_ACCOUNT: i64 = 200 * 1024 * 1024;
/// The longest name an Armory item may have, in characters.
pub const ITEM_NAME_MAX: usize = 48;
/// The most settings a mode may hold (in `settings` and in `placed` each).
const SETTINGS_MAX: usize = 200;
/// The most numbers a list value may hold, all levels together.
const LIST_MAX: usize = 512;
/// The most graphics slots a mode may pick for.
pub const GRAPHICS_MAX: usize = 8;

/// What an Armory item is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A game mode (`foundation.mode/1`).
    Mode,
    /// A map (`.lvl`).
    Map,
    /// A tileset: a 304×160, 8-bit BMP.
    Tileset,
    /// A graphic the size of one of the stock sheets.
    Graphic,
    /// A banner: a 12×8 BMP.
    Banner,
    /// A map object: a BMP or PNG of any size up to 1024×1024, for a zone to place on a map
    /// (an LVZ image, such as an escort beacon).
    MapObject,
    /// A level file (`.lvz`).
    Lvz,
}

impl Kind {
    /// Every kind.
    pub const ALL: [Kind; 7] = [
        Kind::Mode,
        Kind::Map,
        Kind::Tileset,
        Kind::Graphic,
        Kind::Banner,
        Kind::MapObject,
        Kind::Lvz,
    ];

    /// The kind's name, in the API and the database.
    pub fn name(self) -> &'static str {
        match self {
            Kind::Mode => "mode",
            Kind::Map => "map",
            Kind::Tileset => "tileset",
            Kind::Graphic => "graphic",
            Kind::Banner => "banner",
            Kind::MapObject => "mapobject",
            Kind::Lvz => "lvz",
        }
    }

    /// The kind with this name.
    pub fn parse(s: &str) -> Option<Kind> {
        Kind::ALL.into_iter().find(|k| k.name() == s)
    }

    /// Whether items of this kind are files.
    pub fn is_file(self) -> bool {
        self != Kind::Mode
    }
}

/// A file the site service checked and wrote, to keep as an Armory item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewFile {
    /// What it is (a file kind).
    pub kind: Kind,
    /// Its name, as the owner gave it.
    pub name: String,
    /// The pilot name to credit, one of the account's own.
    pub made_by: String,
    /// For a graphic, the stock sheet it replaces.
    pub sheet: Option<String>,
    /// Its length in bytes.
    pub size: i64,
    /// Its SHA-256, in lower-case hex.
    pub sha256: String,
    /// The random name the service wrote it under, if these bytes are not kept already.
    pub file: String,
    /// How it was made, if the uploader said ([`check_credit`]).
    pub credit: Option<Credit>,
}

/// The longest prompt a credit keeps, in characters.
pub const PROMPT_MAX: usize = 500;

/// How a file was made.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// A procedural generator, from a seed.
    Procedural,
    /// From a picture the maker drew or loaded.
    Picture,
    /// From a 3D model (made by a model service, or by hand), rendered.
    Model,
    /// By an image service, from a prompt.
    Prompt,
    /// An image service's restyle of an existing picture.
    Restyle,
}

impl Source {
    /// Whether a file made this way was made by a service, which the credit then names.
    pub fn by_service(self) -> bool {
        matches!(self, Source::Prompt | Source::Restyle)
    }
}

/// How a file was made, as its uploader says: the tool or service, its model, the prompt it was
/// given, and when. Kept with the item and every snapshot and copy of it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Credit {
    /// The service or generator, as a short id (`pixellab`, `tripo`, `shiplab`): 1 to 32 of
    /// `a`–`z`, `0`–`9`, `.`, `_`, `-`. Needed for `prompt` and `restyle`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// The model or generator version: 1 to 64 printable characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The prompt, at most [`PROMPT_MAX`] characters, kept trimmed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// When it was made (Unix seconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub made_at: Option<i64>,
    /// How it was made.
    pub source: Source,
}

/// The `provider` rule: 1 to 32 of `a`–`z`, `0`–`9`, `.`, `_`, `-`.
fn provider_ok(p: &str) -> bool {
    (1..=32).contains(&p.len())
        && p.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b".-_".contains(&b))
}

/// Checks a credit given as JSON, and returns it as it is kept (the prompt trimmed, an empty one
/// dropped).
pub fn check_credit(json: &str) -> Result<Credit, Error> {
    let mut c: Credit = serde_json::from_str(json).map_err(|_| {
        bad(
            "A credit is a JSON object: {\"source\": \"procedural\", \"picture\", \"model\", \
             \"prompt\" or \"restyle\", and optionally \"provider\", \"model\", \"prompt\" and \
             \"made_at\"}.",
        )
    })?;
    if let Some(p) = &c.provider
        && !provider_ok(p)
    {
        return Err(bad(
            "A credit's provider is 1 to 32 of a-z, 0-9, dot, dash and underscore.",
        ));
    }
    if c.source.by_service() && c.provider.is_none() {
        return Err(bad(
            "A credit for something an image service made names the provider.",
        ));
    }
    if let Some(m) = &c.model {
        let len = m.chars().count();
        if !(1..=64).contains(&len) || m.chars().any(char::is_control) {
            return Err(bad(
                "A credit's model is 1 to 64 characters, no control characters.",
            ));
        }
    }
    if let Some(p) = c.prompt.take() {
        let p = p.trim();
        if p.chars().count() > PROMPT_MAX {
            return Err(bad(format!(
                "A credit's prompt is at most {PROMPT_MAX} characters."
            )));
        }
        if p.chars().any(|ch| ch.is_control() && ch != '\n') {
            return Err(bad(
                "A credit's prompt has no control characters but line breaks.",
            ));
        }
        if !p.is_empty() {
            c.prompt = Some(p.to_owned());
        }
    }
    if c.made_at.is_some_and(|t| t < 0) {
        return Err(bad("A credit's made_at is a Unix time in seconds."));
    }
    Ok(c)
}

/// A kept credit, read back. A credit that no longer reads is dropped (it was checked when kept).
pub(crate) fn credit_of(json: Option<&str>) -> Option<Credit> {
    json.and_then(|j| serde_json::from_str(j).ok())
}

/// A credit as it is kept.
pub(crate) fn credit_json(c: Option<&Credit>) -> Result<Option<String>, Error> {
    c.map(|c| serde_json::to_string(c).map_err(|_| Error::Internal))
        .transpose()
}

/// The feature a game mode configures.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct FeatureRef {
    /// The feature id.
    pub id: String,
    /// Its version.
    pub version: String,
}

/// An Armory item as its owner sees it in a list.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Item {
    /// Its id.
    pub id: String,
    /// `mode`.
    pub kind: &'static str,
    /// Its name.
    pub name: String,
    /// The pilot name it is credited to.
    pub made_by: String,
    /// For a game mode, the feature it configures.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub feature: Option<FeatureRef>,
    /// Its length in bytes.
    pub size: i64,
    /// When it was first kept (Unix seconds).
    pub created_at: i64,
    /// When it last changed.
    pub updated_at: i64,
    /// The shared item a kept copy came from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kept_from: Option<String>,
    /// Where it stands in the Foundry, if it is shared.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shared: Option<crate::foundry::Shared>,
    /// For a file kind, the name its file is served under.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// For a graphic, the stock sheet it replaces.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sheet: Option<String>,
    /// For a file kind, its SHA-256 (what an owner write names beside the file's URL).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// For a file kind, how it was made, if its uploader said.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credit: Option<Credit>,
}

/// An Armory item with what it holds.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct ItemWithBody {
    /// The item.
    #[serde(flatten)]
    pub item: Item,
    /// For a game mode, its `foundation.mode/1` object.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<Value>,
}

/// A game mode that passed [`check_mode`]: the object to keep (with `name` trimmed and `made_by`
/// as the account spells it) and the parts kept beside it.
#[derive(Debug, Clone, PartialEq)]
pub struct Mode {
    /// The object, as it is kept.
    pub value: Value,
    /// Its name.
    pub name: String,
    /// Its credit.
    pub made_by: String,
    /// Its feature.
    pub feature: FeatureRef,
}

fn bad(why: impl Into<String>) -> Error {
    Error::InvalidItem(why.into())
}

/// Checks a game mode's JSON for an account holding `names`.
pub fn check_mode(bytes: &[u8], names: &[PilotName]) -> Result<Mode, Error> {
    if bytes.len() > MODE_MAX_BYTES {
        return Err(bad(format!(
            "A game mode is at most {} KiB.",
            MODE_MAX_BYTES / 1024
        )));
    }
    let v: Value = serde_json::from_slice(bytes)
        .map_err(|_| bad("That is not a game mode file: it is not JSON."))?;
    let Value::Object(mut o) = v else {
        return Err(bad("A game mode is a JSON object."));
    };
    if let Some(k) = o.keys().find(|k| {
        !matches!(
            k.as_str(),
            "format" | "name" | "made_by" | "feature" | "settings" | "placed" | "graphics"
        )
    }) {
        return Err(bad(format!("A game mode has no member \"{}\".", clip(k))));
    }
    if o.get("format").and_then(Value::as_str) != Some(MODE_FORMAT) {
        return Err(bad(format!(
            "A game mode says \"format\": \"{MODE_FORMAT}\"."
        )));
    }

    let name = item_name(o.get("name").and_then(Value::as_str).unwrap_or(""))?;
    let made_by = credit(o.get("made_by"), names)?;
    let feature = feature(o.get("feature"))?;
    match o.get("settings") {
        Some(Value::Object(s)) => settings(s, "settings")?,
        _ => {
            return Err(bad(
                "A game mode has \"settings\": an object, empty if none.",
            ));
        }
    }
    if let Some(p) = o.get("placed") {
        placed(p)?;
    }
    if let Some(g) = o.get("graphics") {
        graphics(g)?;
    }

    o.insert("name".into(), Value::String(name.clone()));
    o.insert("made_by".into(), Value::String(made_by.clone()));
    Ok(Mode {
        value: Value::Object(o),
        name,
        made_by,
        feature,
    })
}

/// Checks an item's name and returns it trimmed.
pub fn item_name(input: &str) -> Result<String, Error> {
    let n = input.trim();
    let len = n.chars().count();
    if len == 0 || len > ITEM_NAME_MAX {
        return Err(bad(format!("A name is 1 to {ITEM_NAME_MAX} characters.")));
    }
    if n.chars().any(char::is_control) {
        return Err(bad("A name has no control characters."));
    }
    Ok(n.to_owned())
}

fn credit(v: Option<&Value>, names: &[PilotName]) -> Result<String, Error> {
    let want = v.and_then(Value::as_str).unwrap_or("").trim();
    names
        .iter()
        .find(|n| rules::name_key(&n.name) == rules::name_key(want))
        .map(|n| n.name.clone())
        .ok_or_else(|| bad("\"made_by\" is one of your own pilot names."))
}

/// The `feature-bundle` id rule: 1 to 64 of `a`–`z`, `0`–`9`, `.`, `_`, `-`.
fn feature_id_ok(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b".-_".contains(&b))
}

/// `major.minor.patch`, each a number without a leading zero.
fn version_ok(v: &str) -> bool {
    let parts: Vec<&str> = v.split('.').collect();
    parts.len() == 3
        && parts.iter().all(|p| {
            !p.is_empty()
                && p.len() <= 9
                && p.bytes().all(|b| b.is_ascii_digit())
                && (p.len() == 1 || !p.starts_with('0'))
        })
}

fn feature(v: Option<&Value>) -> Result<FeatureRef, Error> {
    let Some(Value::Object(f)) = v else {
        return Err(bad(
            "A game mode names its bundle in \"feature\": {\"id\": …, \"version\": …}.",
        ));
    };
    if f.keys().any(|k| k != "id" && k != "version") {
        return Err(bad("\"feature\" holds only \"id\" and \"version\"."));
    }
    let id = f.get("id").and_then(Value::as_str).unwrap_or("");
    if !feature_id_ok(id) {
        return Err(bad("A bundle id is 1 to 64 of a-z, 0-9, '.', '_' and '-'."));
    }
    let version = f.get("version").and_then(Value::as_str).unwrap_or("");
    if !version_ok(version) {
        return Err(bad("A bundle version is major.minor.patch, like 1.2.0."));
    }
    Ok(FeatureRef {
        id: id.to_owned(),
        version: version.to_owned(),
    })
}

fn key_ok(k: &str) -> bool {
    (1..=64).contains(&k.len()) && k.bytes().all(|b| b.is_ascii_graphic())
}

fn settings(s: &Map<String, Value>, what: &str) -> Result<(), Error> {
    if s.len() > SETTINGS_MAX {
        return Err(bad(format!(
            "\"{what}\" holds at most {SETTINGS_MAX} settings."
        )));
    }
    for (k, v) in s {
        if !key_ok(k) {
            return Err(bad(format!(
                "A setting's name is 1 to 64 printable characters with no space; \"{}\" is not.",
                clip(k)
            )));
        }
        let ok = match v {
            Value::String(_) | Value::Bool(_) => true,
            Value::Number(n) => n.as_f64().is_some_and(f64::is_finite),
            Value::Array(_) => list_ok(v, 0, &mut 0),
            Value::Null | Value::Object(_) => false,
        };
        if !ok {
            return Err(bad(format!(
                "The setting \"{}\" is a text, a number, true or false, or a list of numbers.",
                clip(k)
            )));
        }
    }
    Ok(())
}

/// A list of numbers, or a list of lists of numbers, with at most [`LIST_MAX`] numbers in all.
fn list_ok(v: &Value, depth: usize, count: &mut usize) -> bool {
    match v {
        Value::Number(n) => {
            *count += 1;
            *count <= LIST_MAX && n.as_f64().is_some_and(f64::is_finite)
        }
        Value::Array(a) if depth < 2 => a.iter().all(|x| list_ok(x, depth + 1, count)),
        _ => false,
    }
}

fn placed(v: &Value) -> Result<(), Error> {
    let Value::Object(p) = v else {
        return Err(bad("\"placed\" is {\"map_sha256\": …, \"settings\": {…}}."));
    };
    if p.keys().any(|k| k != "map_sha256" && k != "settings") {
        return Err(bad(
            "\"placed\" holds only \"map_sha256\" and \"settings\".",
        ));
    }
    let sha = p.get("map_sha256").and_then(Value::as_str).unwrap_or("");
    if sha.len() != 64
        || !sha
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(bad(
            "\"placed\" names its map by \"map_sha256\": 64 lower-case hex digits.",
        ));
    }
    match p.get("settings") {
        Some(Value::Object(s)) => settings(s, "placed.settings"),
        _ => Err(bad("\"placed\" has \"settings\": an object.")),
    }
}

/// A graphics slot's id: 1 to 32 of `a`–`z`, `0`–`9`, `_` and `-`.
fn slot_ok(s: &str) -> bool {
    (1..=32).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(&b))
}

/// An Armory or Foundry id: 1 to 64 of `A`–`Z`, `a`–`z`, `0`–`9`, `_` and `-`.
fn pick_id_ok(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}

fn graphics(v: &Value) -> Result<(), Error> {
    let Value::Object(g) = v else {
        return Err(bad(
            "\"graphics\" is an object: a pick for each slot, by the slot's id.",
        ));
    };
    if g.len() > GRAPHICS_MAX {
        return Err(bad(format!(
            "\"graphics\" picks for at most {GRAPHICS_MAX} slots."
        )));
    }
    for (slot, pick) in g {
        if !slot_ok(slot) {
            return Err(bad(format!(
                "A graphics slot is 1 to 32 of a-z, 0-9, '_' and '-'; \"{}\" is not.",
                clip(slot)
            )));
        }
        let Value::Object(p) = pick else {
            return Err(bad(format!(
                "The pick for \"{slot}\" is an object, like {{\"from\": \"stock\"}}."
            )));
        };
        match p.get("from").and_then(Value::as_str) {
            Some("stock") => {
                if p.len() != 1 {
                    return Err(bad(format!(
                        "A stock pick (\"{slot}\") holds only \"from\"."
                    )));
                }
            }
            Some("mine" | "foundry") => {
                if p.keys()
                    .any(|k| !matches!(k.as_str(), "from" | "id" | "name"))
                {
                    return Err(bad(format!(
                        "The pick for \"{slot}\" holds only \"from\", \"id\" and \"name\"."
                    )));
                }
                if !p.get("id").and_then(Value::as_str).is_some_and(pick_id_ok) {
                    return Err(bad(format!(
                        "The pick for \"{slot}\" names its file by \"id\": 1 to 64 of A-Z, a-z, 0-9, '_' and '-'."
                    )));
                }
                match p.get("name") {
                    None => {}
                    Some(Value::String(n))
                        if n.chars().count() <= ITEM_NAME_MAX
                            && !n.chars().any(char::is_control) => {}
                    Some(_) => {
                        return Err(bad(format!(
                            "The name in the pick for \"{slot}\" is a text of at most {ITEM_NAME_MAX} characters, with no control characters."
                        )));
                    }
                }
            }
            _ => {
                return Err(bad(format!(
                    "The pick for \"{slot}\" says where it is \"from\": \"stock\", \"mine\" or \"foundry\"."
                )));
            }
        }
    }
    Ok(())
}

/// At most 32 characters of something a request said, for a message.
fn clip(s: &str) -> String {
    let mut out: String = s.chars().filter(|c| !c.is_control()).take(32).collect();
    if s.chars().count() > 32 {
        out.push('…');
    }
    out
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn item(row: &ArmoryRow) -> Item {
    let feature = row.body.as_deref().and_then(|b| {
        let v: Value = serde_json::from_str(b).ok()?;
        let f = v.get("feature")?;
        Some(FeatureRef {
            id: f.get("id")?.as_str()?.to_owned(),
            version: f.get("version")?.as_str()?.to_owned(),
        })
    });
    Item {
        id: row.id.clone(),
        kind: Kind::parse(&row.kind).map_or("mode", Kind::name),
        name: row.name.clone(),
        made_by: row.made_by.clone(),
        feature,
        size: row.size,
        created_at: row.created_at,
        updated_at: row.updated_at,
        kept_from: row.kept_from.clone(),
        shared: None,
        file: row.file.clone(),
        sheet: row.sheet.clone(),
        sha256: row.file.as_ref().map(|_| row.sha256.clone()),
        credit: credit_of(row.credit.as_deref()),
    }
}

/// Whether the account has room for one more file item of `size` bytes.
pub(crate) fn file_room(
    tx: &crate::store::Tx<'_>,
    account_id: i64,
    size: i64,
) -> Result<(), Error> {
    let (count, bytes) = tx.armory_file_use(account_id)?;
    if count >= FILES_PER_ACCOUNT || bytes.saturating_add(size) > FILE_BYTES_PER_ACCOUNT {
        return Err(Error::ArmoryFull);
    }
    Ok(())
}

/// Where each of the account's shared items stands, by Armory id.
fn shared_by_armory(
    tx: &crate::store::Tx<'_>,
    account_id: i64,
) -> Result<std::collections::BTreeMap<String, crate::foundry::Shared>, Error> {
    Ok(tx
        .foundry_of_account(account_id)?
        .iter()
        .map(|(r, n)| (r.armory_id.clone(), crate::foundry::shared(r, *n)))
        .collect())
}

fn with_body(row: &ArmoryRow) -> ItemWithBody {
    ItemWithBody {
        item: item(row),
        mode: row
            .body
            .as_deref()
            .and_then(|b| serde_json::from_str(b).ok()),
    }
}

fn mode_row(id: String, m: &Mode, now: i64) -> Result<ArmoryRow, Error> {
    let body = serde_json::to_string(&m.value).map_err(|_| Error::Internal)?;
    Ok(ArmoryRow {
        id,
        kind: Kind::Mode.name().into(),
        name: m.name.clone(),
        made_by: m.made_by.clone(),
        feature_id: Some(m.feature.id.clone()),
        size: body.len() as i64,
        sha256: hex(&Sha256::digest(body.as_bytes())),
        body: Some(body),
        kept_from: None,
        created_at: now,
        updated_at: now,
        file: None,
        sheet: None,
        credit: None,
    })
}

impl Accounts {
    /// The account's Armory items of `kind` (every kind when `None`), last changed first.
    pub fn armory(&self, account_id: i64, kind: Option<Kind>) -> Result<Vec<Item>, Error> {
        let mut db = self.db();
        let tx = db.tx()?;
        let shared = shared_by_armory(&tx, account_id)?;
        Ok(tx
            .armory_items(account_id, kind.map(Kind::name))?
            .iter()
            .map(|r| Item {
                shared: shared.get(&r.id).cloned(),
                ..item(r)
            })
            .collect())
    }

    /// One of the account's Armory items, with what it holds. [`Error::NoSuchItem`] for an item
    /// that is not the account's, the same as for one that does not exist.
    pub fn armory_item(&self, account_id: i64, id: &str) -> Result<ItemWithBody, Error> {
        let mut db = self.db();
        let tx = db.tx()?;
        let row = tx.armory_item(account_id, id)?.ok_or(Error::NoSuchItem)?;
        let mut out = with_body(&row);
        out.item.shared = shared_by_armory(&tx, account_id)?.remove(&row.id);
        Ok(out)
    }

    /// Keeps a new game mode from its JSON.
    pub fn save_mode(&self, account_id: i64, bytes: &[u8]) -> Result<ItemWithBody, Error> {
        let id = secret::random_text(16)?;
        let now = self.clock.now();
        let mut db = self.db();
        let tx = db.tx()?;
        let mode = check_mode(bytes, &tx.names(account_id)?)?;
        if tx.armory_count(account_id, Kind::Mode.name())? >= MODES_PER_ACCOUNT {
            return Err(Error::ArmoryFull);
        }
        let row = mode_row(id, &mode, now)?;
        tx.insert_armory_item(account_id, &row)?;
        tx.commit()?;
        Ok(with_body(&row))
    }

    /// Keeps a file the site service checked, as a new item. Returns the item and the name the
    /// bytes are kept under: `file.file` if they are new, or the name of the file that already
    /// holds them (the service then drops what it wrote).
    pub fn save_file(
        &self,
        account_id: i64,
        file: &NewFile,
        site_bytes: i64,
    ) -> Result<(ItemWithBody, String), Error> {
        if !file.kind.is_file() {
            return Err(Error::Internal);
        }
        let name = item_name(&file.name)?;
        let id = secret::random_text(16)?;
        let now = self.clock.now();
        let mut db = self.db();
        let tx = db.tx()?;
        let made_by = credit(
            Some(&Value::String(file.made_by.clone())),
            &tx.names(account_id)?,
        )?;
        file_room(&tx, account_id, file.size)?;
        if tx.armory_file_by_sha(&file.sha256)?.is_none()
            && tx.uploads_total()?.saturating_add(file.size) > site_bytes
        {
            return Err(Error::UploadLimit(crate::UploadLimit::Site));
        }
        let kept = tx.insert_armory_file(&file.file, &file.sha256, file.size, now)?;
        let row = ArmoryRow {
            id,
            kind: file.kind.name().into(),
            name,
            made_by,
            feature_id: None,
            body: None,
            size: file.size,
            sha256: file.sha256.clone(),
            kept_from: None,
            created_at: now,
            updated_at: now,
            file: Some(kept.clone()),
            sheet: file.sheet.clone(),
            credit: credit_json(file.credit.as_ref())?,
        };
        tx.insert_armory_item(account_id, &row)?;
        tx.commit()?;
        Ok((with_body(&row), kept))
    }

    /// Whether the account has room for one more file item of `size` bytes, and the site for
    /// `size` more bytes if they are new: checked before the service reads a large body.
    pub fn file_room(&self, account_id: i64, size: i64) -> Result<(), Error> {
        let mut db = self.db();
        let tx = db.tx()?;
        file_room(&tx, account_id, size)
    }

    /// The name of the Armory file holding these bytes, if one does.
    pub fn armory_file_by_sha(&self, sha256: &str) -> Result<Option<String>, Error> {
        let mut db = self.db();
        db.tx()?.armory_file_by_sha(sha256)
    }

    /// Whether an Armory file may be served: it is recorded and some item or snapshot names it.
    pub fn armory_file_live(&self, name: &str) -> Result<bool, Error> {
        let mut db = self.db();
        db.tx()?.armory_file_live(name)
    }

    /// Whether an Armory file is recorded at all (the tidy keeps recorded files).
    pub fn armory_file_known(&self, name: &str) -> Result<bool, Error> {
        let mut db = self.db();
        db.tx()?.armory_file_known(name)
    }

    /// Forgets the Armory files nothing names, recorded over an hour ago, and returns their names
    /// for the service to remove.
    pub fn prune_armory_files(&self) -> Result<Vec<String>, Error> {
        let before = self.clock.now() - 3600;
        let mut db = self.db();
        let tx = db.tx()?;
        let gone = tx.prune_armory_files(before)?;
        tx.commit()?;
        Ok(gone)
    }

    /// Replaces one of the account's game modes with new JSON (a rename is a replace with a new
    /// `name`). Its id and when it was first kept stay.
    pub fn replace_mode(
        &self,
        account_id: i64,
        id: &str,
        bytes: &[u8],
    ) -> Result<ItemWithBody, Error> {
        let now = self.clock.now();
        let mut db = self.db();
        let tx = db.tx()?;
        let old = tx.armory_item(account_id, id)?.ok_or(Error::NoSuchItem)?;
        if old.kind != Kind::Mode.name() {
            return Err(bad(
                "A file is not replaced: upload it again as a new item.",
            ));
        }
        // A kept copy may keep its maker's credit; anything else is credited to the account.
        let mut names = tx.names(account_id)?;
        names.push(PilotName {
            name: old.made_by.clone(),
            created_at: 0,
        });
        let mode = check_mode(bytes, &names)?;
        let row = ArmoryRow {
            created_at: old.created_at,
            kept_from: old.kept_from,
            ..mode_row(old.id, &mode, now)?
        };
        if !tx.replace_armory_item(account_id, &row)? {
            return Err(Error::NoSuchItem);
        }
        let shared = shared_by_armory(&tx, account_id)?.remove(&row.id);
        tx.commit()?;
        let mut out = with_body(&row);
        out.item.shared = shared;
        Ok(out)
    }

    /// Renames one of the account's Armory items, of any kind. A game mode's JSON gets the new
    /// `name` too, checked again as a replace is. Its id, contents and when it was first kept
    /// stay; a shared snapshot keeps the old name until the item is shared again.
    pub fn rename_armory_item(
        &self,
        account_id: i64,
        id: &str,
        name: &str,
    ) -> Result<ItemWithBody, Error> {
        let name = item_name(name)?;
        let now = self.clock.now();
        let mut db = self.db();
        let tx = db.tx()?;
        let old = tx.armory_item(account_id, id)?.ok_or(Error::NoSuchItem)?;
        let row = if old.kind == Kind::Mode.name() {
            let mut v: Value = old
                .body
                .as_deref()
                .and_then(|b| serde_json::from_str(b).ok())
                .ok_or(Error::Internal)?;
            v["name"] = Value::String(name);
            let bytes = serde_json::to_vec(&v).map_err(|_| Error::Internal)?;
            // A kept copy may keep its maker's credit, as for a replace.
            let mut names = tx.names(account_id)?;
            names.push(PilotName {
                name: old.made_by.clone(),
                created_at: 0,
            });
            let mode = check_mode(&bytes, &names)?;
            ArmoryRow {
                created_at: old.created_at,
                kept_from: old.kept_from.clone(),
                ..mode_row(old.id.clone(), &mode, now)?
            }
        } else {
            ArmoryRow {
                name,
                updated_at: now,
                ..old
            }
        };
        if !tx.replace_armory_item(account_id, &row)? {
            return Err(Error::NoSuchItem);
        }
        let shared = shared_by_armory(&tx, account_id)?.remove(&row.id);
        tx.commit()?;
        let mut out = with_body(&row);
        out.item.shared = shared;
        Ok(out)
    }

    /// Removes one of the account's Armory items.
    pub fn remove_armory_item(&self, account_id: i64, id: &str) -> Result<(), Error> {
        let mut db = self.db();
        let tx = db.tx()?;
        if !tx.delete_armory_item(account_id, id)? {
            return Err(Error::NoSuchItem);
        }
        tx.commit()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names() -> Vec<PilotName> {
        vec![PilotName {
            name: "Nova".into(),
            created_at: 0,
        }]
    }

    fn mode(extra: &str) -> String {
        format!(
            r#"{{"format":"foundation.mode/1","name":" Fast duel ","made_by":"nova",
               "feature":{{"id":"foundation.duel","version":"0.2.0"}},
               "settings":{{"rounds":3,"sudden_death":true,"title":"Duel","box":[1,2,3,4],
                            "route":[[1,2],[3,4]]}}{extra}}}"#
        )
    }

    #[test]
    fn a_good_mode_is_kept_trimmed_and_credited_as_the_account_spells_it() {
        let m = check_mode(mode("").as_bytes(), &names()).expect("mode");
        assert_eq!(m.name, "Fast duel");
        assert_eq!(m.made_by, "Nova");
        assert_eq!(m.value["made_by"], "Nova");
        assert_eq!(m.feature.id, "foundation.duel");
        let placed = format!(
            r#","placed":{{"map_sha256":"{}","settings":{{"spawn":[5,5]}}}}"#,
            "a".repeat(64)
        );
        assert!(check_mode(mode(&placed).as_bytes(), &names()).is_ok());
    }

    #[test]
    fn a_mode_keeps_its_graphics_picks() {
        let picks = r#","graphics":{"flag":{"from":"mine","id":"AbC-12_x","name":"Gold flag"},
                       "beacon":{"from":"stock"},"goal":{"from":"foundry","id":"f9"},
                       "ball":{"from":"mine","id":"a1","name":""}}"#;
        let m = check_mode(mode(picks).as_bytes(), &names()).expect("mode");
        assert_eq!(m.value["graphics"]["flag"]["name"], "Gold flag");
        assert_eq!(
            m.value["graphics"]["beacon"],
            serde_json::json!({"from": "stock"})
        );
        assert!(check_mode(mode(r#","graphics":{}"#).as_bytes(), &names()).is_ok());
        let eight: Vec<String> = (0..GRAPHICS_MAX)
            .map(|i| format!(r#""s{i}":{{"from":"stock"}}"#))
            .collect();
        let full = format!(r#","graphics":{{{}}}"#, eight.join(","));
        assert!(check_mode(mode(&full).as_bytes(), &names()).is_ok());
        let name48 = format!(
            r#","graphics":{{"flag":{{"from":"mine","id":"a1","name":"{}"}}}}"#,
            "é".repeat(ITEM_NAME_MAX)
        );
        assert!(check_mode(mode(&name48).as_bytes(), &names()).is_ok());
    }

    #[test]
    fn bad_graphics_picks_are_refused_with_a_reason() {
        let nine: Vec<String> = (0..=GRAPHICS_MAX)
            .map(|i| format!(r#""s{i}":{{"from":"stock"}}"#))
            .collect();
        let cases = [
            r#""graphics":[]"#.to_owned(),
            r#""graphics":{"flag":"stock"}"#.to_owned(),
            r#""graphics":{"Flag":{"from":"stock"}}"#.to_owned(),
            format!(r#""graphics":{{"{}":{{"from":"stock"}}}}"#, "s".repeat(33)),
            r#""graphics":{"flag":{"from":"web","id":"a1"}}"#.to_owned(),
            r#""graphics":{"flag":{}}"#.to_owned(),
            r#""graphics":{"flag":{"from":"stock","id":"a1"}}"#.to_owned(),
            r#""graphics":{"flag":{"from":"mine"}}"#.to_owned(),
            r#""graphics":{"flag":{"from":"mine","id":""}}"#.to_owned(),
            r#""graphics":{"flag":{"from":"mine","id":12}}"#.to_owned(),
            r#""graphics":{"flag":{"from":"foundry","id":"../x"}}"#.to_owned(),
            format!(
                r#""graphics":{{"flag":{{"from":"mine","id":"{}"}}}}"#,
                "a".repeat(65)
            ),
            r#""graphics":{"flag":{"from":"mine","id":"a1","name":3}}"#.to_owned(),
            r#""graphics":{"flag":{"from":"mine","id":"a1","name":"ab"}}"#.to_owned(),
            format!(
                r#""graphics":{{"flag":{{"from":"mine","id":"a1","name":"{}"}}}}"#,
                "x".repeat(ITEM_NAME_MAX + 1)
            ),
            r#""graphics":{"flag":{"from":"mine","id":"a1","url":"/x"}}"#.to_owned(),
            format!(r#""graphics":{{{}}}"#, nine.join(",")),
        ];
        for c in cases {
            let b = mode(&format!(",{c}"));
            match check_mode(b.as_bytes(), &names()) {
                Err(Error::InvalidItem(why)) => assert!(!why.is_empty(), "{c}"),
                other => panic!("{c}: {other:?}"),
            }
        }
    }

    #[test]
    fn bad_modes_are_refused_with_a_reason() {
        let bad_cases = [
            "not json".to_owned(),
            "[1]".to_owned(),
            mode(r#","extra":1"#),
            mode("").replace("foundation.mode/1", "foundation.mode/2"),
            mode("").replace("nova", "Vega"),
            mode("").replace(" Fast duel ", ""),
            mode("").replace(" Fast duel ", &"x".repeat(49)),
            mode("").replace(" Fast duel ", "a\u{7}b"),
            mode("").replace("foundation.duel", "Foundation.Duel"),
            mode("").replace("0.2.0", "0.2"),
            mode("").replace("0.2.0", "01.2.0"),
            mode("").replace(r#""rounds":3"#, r#""rounds":null"#),
            mode("").replace(r#""rounds":3"#, r#""rounds":{"a":1}"#),
            mode("").replace(r#""rounds":3"#, r#""bad key":3"#),
            mode("").replace(r#""rounds":3"#, r#""rounds":[[[1]]]"#),
            mode("").replace(r#""rounds":3"#, r#""rounds":["a"]"#),
            mode(r#","placed":{"map_sha256":"ABC","settings":{}}"#),
            mode(r#","placed":{"map_sha256":"x","settings":{},"more":1}"#),
            r#"{"format":"foundation.mode/1","name":"x","made_by":"Nova","feature":{"id":"a","version":"1.0.0"}}"#.to_string(),
            r#"{"format":"foundation.mode/1","name":"x","made_by":"Nova","feature":{"id":"a","version":"1.0.0","x":1},"settings":{}}"#.to_string(),
        ];
        for b in bad_cases {
            match check_mode(b.as_bytes(), &names()) {
                Err(Error::InvalidItem(why)) => assert!(!why.is_empty(), "{b}"),
                other => panic!("{b}: {other:?}"),
            }
        }
        let big = mode("").replace("Duel", &"d".repeat(MODE_MAX_BYTES));
        assert!(matches!(
            check_mode(big.as_bytes(), &names()),
            Err(Error::InvalidItem(_))
        ));
        let many: String = (0..=LIST_MAX)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let long_list = mode("").replace("[1,2,3,4]", &format!("[{many}]"));
        assert!(check_mode(long_list.as_bytes(), &names()).is_err());
    }

    #[test]
    fn versions_and_ids_follow_the_bundle_rules() {
        for v in ["0.0.0", "1.2.3", "10.20.30"] {
            assert!(version_ok(v), "{v}");
        }
        for v in ["1.2", "1.2.3.4", "a.b.c", "1.02.3", "", "1..3"] {
            assert!(!version_ok(v), "{v}");
        }
        assert!(feature_id_ok("example.beacon-run_2"));
        assert!(!feature_id_ok(&"a".repeat(65)));
        assert!(!feature_id_ok("Up"));
        assert!(!feature_id_ok(""));
    }
}
