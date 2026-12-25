//! Zone-link frames, codes and the proof (spec `zone-link` 0.3.0): pure
//! functions, run by the conformance vectors.
//!
//! The same as oss-server's `zonelink::proto` (the zone end), so the two ends read the spec alike.
//! Both are checked against the spec's vectors; a shared crate can replace both copies later.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// The protocol version this module speaks.
pub const PROTOCOL: u32 = 1;
/// The WebSocket subprotocol.
pub const SUBPROTOCOL: &str = "zone-link.1";
/// Largest frame either side accepts, in bytes of UTF-8.
pub const MAX_FRAME: usize = 4 * 1024 * 1024;
/// The code alphabet (Crockford's base 32).
pub const ALPHABET: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// Why a frame was refused (the spec's harness errors).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameError {
    /// Not a JSON object, or a member missing, mistyped or out of range.
    Malformed,
    /// Over the size limit.
    Oversize,
    /// `type` names no frame of this version.
    UnknownType,
}

impl FrameError {
    /// The spec's error code.
    pub fn code(self) -> &'static str {
        match self {
            Self::Malformed => "malformed",
            Self::Oversize => "oversize",
            Self::UnknownType => "unknown_type",
        }
    }
}

/// `{"code", "message"}`, and for a feature op's error the members that op adds (`stage`,
/// `rolled_back`, `arena`, `check`, `unmet`, `settings`, `by`), kept as the zone sent them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorObj {
    /// What went wrong, from the spec's lists.
    pub code: String,
    /// For a person to read.
    #[serde(default)]
    pub message: String,
    /// Any other members.
    #[serde(flatten)]
    pub detail: Map<String, Value>,
}

impl ErrorObj {
    /// An error object.
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            message: message.into(),
            detail: Map::new(),
        }
    }
}

/// Server software, as in `hello`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Software {
    /// Program name.
    pub name: String,
    /// Its version.
    pub version: String,
}

/// A claim in `hello`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claim {
    /// The code, in normal form.
    pub code: String,
    /// Who typed it, or `None` when it came from configuration.
    pub name: Option<String>,
}

/// The stages of `install_feature` and `update_feature`, in order, as `progress` names them.
pub const STAGES: &[&str] = &["fetching", "checking", "installing", "starting"];

/// Every frame of zone-link 0.3.0.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(missing_docs)]
pub enum Frame {
    Hello {
        protocol: u32,
        software: Software,
        ops: Vec<String>,
        scopes: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        zone_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        claim: Option<Claim>,
    },
    Challenge {
        nonce: String,
    },
    Auth {
        proof: String,
    },
    Welcome {
        zone_id: String,
        secret: String,
        binding: Option<String>,
    },
    Ready {
        zone_id: String,
        /// Since 0.3.1: the highest arena log `seq` the site holds; the zone catches it up.
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        arena_after: Option<u64>,
        /// Since 0.4.0: whether the site reads `changed` events.
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        arena_changes: Option<bool>,
    },
    Bind {
        #[serde(rename = "ref")]
        reference: String,
        code: String,
        name: String,
    },
    Bound {
        #[serde(rename = "ref")]
        reference: String,
        binding: String,
    },
    BindFailed {
        #[serde(rename = "ref")]
        reference: String,
        error: ErrorObj,
    },
    Unbind {
        binding: String,
    },
    Unlink,
    Req {
        id: String,
        op: String,
        binding: String,
        #[serde(default)]
        args: Map<String, Value>,
    },
    Res {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ok: Option<Map<String, Value>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<ErrorObj>,
    },
    Progress {
        id: String,
        stage: String,
    },
    Revoked,
    Error {
        error: ErrorObj,
    },
    /// Since 0.3.0: a change in the zone's arena log. `event` is read with [`arena_event`].
    ArenaEvent {
        event: Map<String, Value>,
        /// Since 0.3.1: the arena's record when the zone sent the frame. Read with
        /// [`arena_record`].
        #[serde(
            default,
            deserialize_with = "present",
            skip_serializing_if = "Option::is_none"
        )]
        record: Option<Map<String, Value>>,
    },
}

/// An optional member that, when present, has a value of its type: `null` is not one.
fn present<'de, D, T>(d: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(d).map(Some)
}

const TYPES: &[&str] = &[
    "hello",
    "challenge",
    "auth",
    "welcome",
    "ready",
    "bind",
    "bound",
    "bind_failed",
    "unbind",
    "unlink",
    "req",
    "res",
    "progress",
    "revoked",
    "error",
    "arena_event",
];

/// The kinds of arena log event (spec "Log and events").
pub const ARENA_EVENT_KINDS: &[&str] = &[
    "requested",
    "approved",
    "declined",
    "created",
    "suspended",
    "archived",
    "revived",
    "transferred",
    "changed",
];

/// The kinds of `changed` event the site knows and keeps a summary of: zone-link 0.4.0's owner
/// writes, 0.5.0's owner features, 0.6.0's bots, 0.10.0's co-moderators, 0.27.0's owner scripts,
/// 0.32.0's timers and 0.41.0's owner zone pack looks. Since 0.6.0 `what` is open: a kind not here
/// is kept with its `what` alone and shown generically.
pub const CHANGE_WHATS: &[&str] = &[
    "settings",
    "map",
    "file_added",
    "file_removed",
    "pack",
    "feature_installed",
    "feature_settings",
    "feature_removed",
    "bots",
    "comods",
    "script",
    "timers",
    "zone_pack",
];

/// A valid `zone_info.play_url` (zone-link 0.7.0): 9–512 bytes of printable ASCII, `https://` in
/// lower case, an authority that is a plain host (1–253 of `a`–`z`, `A`–`Z`, `0`–`9`, `.`, `-`) with
/// an optional port from 1 to 65535 without leading zeros, and no `#`. So no credentials, no
/// fragment and no other scheme.
pub fn is_play_url(s: &str) -> bool {
    if !(9..=512).contains(&s.len()) || !s.bytes().all(|b| (0x21..=0x7e).contains(&b)) {
        return false;
    }
    let Some(rest) = s.strip_prefix("https://") else {
        return false;
    };
    if s.contains('#') {
        return false;
    }
    let authority = rest.split(['/', '?']).next().unwrap_or("");
    let (host, port) = match authority.split_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };
    let host_ok = (1..=253).contains(&host.len())
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
    let port_ok = port.is_none_or(|p| {
        !p.is_empty()
            && p.len() <= 5
            && !p.starts_with('0')
            && p.bytes().all(|b| b.is_ascii_digit())
            && p.parse::<u32>().is_ok_and(|n| (1..=65535).contains(&n))
    });
    host_ok && port_ok
}

/// The link into `arena` from a valid `play_url` (zone-link 0.7.0): `?arena=`, or `&arena=` when it
/// already has a query, then the name with every UTF-8 byte but `A`–`Z`, `a`–`z`, `0`–`9`, `-`,
/// `.`, `_` and `~` as `%XX` in upper-case hex.
pub fn join_link(play_url: &str, arena: &str) -> String {
    let mut out = String::with_capacity(play_url.len() + 7 + arena.len() * 3);
    out.push_str(play_url);
    out.push_str(if play_url.contains('?') {
        "&arena="
    } else {
        "?arena="
    });
    for b in arena.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// A `changed` event's `what` (zone-link 0.6.0): 1–32 of `a`–`z`, `0`–`9` and `_`, known or not.
pub fn is_change_what(s: &str) -> bool {
    (1..=32).contains(&s.len())
        && s.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
}

/// The states of an arena record (spec "Records").
pub const ARENA_STATES: &[&str] = &["requested", "active", "declined", "suspended", "archived"];

/// One event of a zone's public arena log, as an `arena_event` frame carries it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ArenaEvent {
    /// 1 for the zone's first event, then one more for each.
    pub seq: u64,
    /// When, in seconds since 1970-01-01 UTC.
    pub at: u64,
    /// The record's name, a requestable name.
    pub arena: String,
    /// One of [`ARENA_EVENT_KINDS`].
    pub kind: String,
    /// The record's owner after the event, in lower case.
    pub owner: String,
    /// The player whose request caused it, in lower case, or `None` when the zone did it.
    pub by: Option<String>,
    /// For `declined` and `suspended`, the public reason.
    pub reason: Option<String>,
    /// For `changed`, what the owner write changed, as the site keeps it: [`change_summary`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change: Option<Value>,
}

/// An arena's record as an `arena_event` frame carries it (spec "Records").
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ArenaRecord {
    /// The arena's name.
    pub name: String,
    /// Its owner's player name.
    pub owner: String,
    /// One of [`ARENA_STATES`].
    pub state: String,
    /// The template it was made from.
    pub template: String,
    /// The owner's pitch.
    pub pitch: String,
    /// For `declined` and `suspended`, the public reason.
    pub reason: Option<String>,
    /// Since zone-link 0.10.0, its co-moderators: player names in lower case, in the order they
    /// were added. Empty when the record has none.
    pub comods: Vec<String>,
}

/// The most co-moderators a record lists (zone-link 0.10.0).
pub const COMODS_MAX: usize = 16;

/// The format characters (Unicode general category Cf, as of Unicode 15.1): bidi overrides,
/// embeddings, isolates and marks, zero-width characters, the byte order mark and the like. They
/// are invisible, and in text shown on a public page they can hide or reorder what is around them.
const FORMAT: &[(u32, u32)] = &[
    (0x00AD, 0x00AD),
    (0x0600, 0x0605),
    (0x061C, 0x061C),
    (0x06DD, 0x06DD),
    (0x070F, 0x070F),
    (0x0890, 0x0891),
    (0x08E2, 0x08E2),
    (0x180E, 0x180E),
    (0x200B, 0x200F),
    (0x202A, 0x202E),
    (0x2060, 0x2064),
    (0x2066, 0x206F),
    (0xFEFF, 0xFEFF),
    (0xFFF9, 0xFFFB),
    (0x110BD, 0x110BD),
    (0x110CD, 0x110CD),
    (0x13430, 0x1343F),
    (0x1BCA0, 0x1BCA3),
    (0x1D173, 0x1D17A),
    (0xE0001, 0xE0001),
    (0xE0020, 0xE007F),
];

/// Whether `c` is a format character (category Cf).
pub fn is_format(c: char) -> bool {
    in_table(FORMAT, c)
}

/// Extended_Pictographic (Unicode emoji-data, 15.1): what may stand on either side of a zero width
/// joiner in an emoji sequence.
const PICTOGRAPHIC: &[(u32, u32)] = &[
    (0x00A9, 0x00A9),
    (0x00AE, 0x00AE),
    (0x203C, 0x203C),
    (0x2049, 0x2049),
    (0x2122, 0x2122),
    (0x2139, 0x2139),
    (0x2194, 0x2199),
    (0x21A9, 0x21AA),
    (0x231A, 0x231B),
    (0x2328, 0x2328),
    (0x2388, 0x2388),
    (0x23CF, 0x23CF),
    (0x23E9, 0x23F3),
    (0x23F8, 0x23FA),
    (0x24C2, 0x24C2),
    (0x25AA, 0x25AB),
    (0x25B6, 0x25B6),
    (0x25C0, 0x25C0),
    (0x25FB, 0x25FE),
    (0x2600, 0x2605),
    (0x2607, 0x2612),
    (0x2614, 0x2685),
    (0x2690, 0x2705),
    (0x2708, 0x2712),
    (0x2714, 0x2714),
    (0x2716, 0x2716),
    (0x271D, 0x271D),
    (0x2721, 0x2721),
    (0x2728, 0x2728),
    (0x2733, 0x2734),
    (0x2744, 0x2744),
    (0x2747, 0x2747),
    (0x274C, 0x274C),
    (0x274E, 0x274E),
    (0x2753, 0x2755),
    (0x2757, 0x2757),
    (0x2763, 0x2767),
    (0x2795, 0x2797),
    (0x27A1, 0x27A1),
    (0x27B0, 0x27B0),
    (0x27BF, 0x27BF),
    (0x2934, 0x2935),
    (0x2B05, 0x2B07),
    (0x2B1B, 0x2B1C),
    (0x2B50, 0x2B50),
    (0x2B55, 0x2B55),
    (0x3030, 0x3030),
    (0x303D, 0x303D),
    (0x3297, 0x3297),
    (0x3299, 0x3299),
    (0x1F000, 0x1F0FF),
    (0x1F10D, 0x1F10F),
    (0x1F12F, 0x1F12F),
    (0x1F16C, 0x1F171),
    (0x1F17E, 0x1F17F),
    (0x1F18E, 0x1F18E),
    (0x1F191, 0x1F19A),
    (0x1F1AD, 0x1F1E5),
    (0x1F201, 0x1F20F),
    (0x1F21A, 0x1F21A),
    (0x1F22F, 0x1F22F),
    (0x1F232, 0x1F23A),
    (0x1F23C, 0x1F23F),
    (0x1F249, 0x1F3FA),
    (0x1F400, 0x1F53D),
    (0x1F546, 0x1F64F),
    (0x1F680, 0x1F6FF),
    (0x1F774, 0x1F77F),
    (0x1F7D5, 0x1F7FF),
    (0x1F80C, 0x1F80F),
    (0x1F848, 0x1F84F),
    (0x1F85A, 0x1F85F),
    (0x1F888, 0x1F88F),
    (0x1F8AE, 0x1F8FF),
    (0x1F90C, 0x1F93A),
    (0x1F93C, 0x1F945),
    (0x1F947, 0x1FAFF),
    (0x1FC00, 0x1FFFD),
];

const ZWJ: char = '\u{200D}';
/// The black flag, which begins a flag tag sequence.
const BLACK_FLAG: char = '\u{1F3F4}';
const CANCEL_TAG: char = '\u{E007F}';

fn in_table(table: &[(u32, u32)], c: char) -> bool {
    let c = u32::from(c);
    table.iter().any(|&(lo, hi)| (lo..=hi).contains(&c))
}

/// Whether `c` is pictographic (Extended_Pictographic).
pub fn is_pictographic(c: char) -> bool {
    in_table(PICTOGRAPHIC, c)
}

/// What may end the emoji before a zero width joiner: a pictograph, a skin-tone modifier or the
/// emoji presentation selector.
fn ends_emoji(c: char) -> bool {
    is_pictographic(c) || ('\u{1F3FB}'..='\u{1F3FF}').contains(&c) || c == '\u{FE0F}'
}

/// A tag character (U+E0020–E007F).
fn is_tag(c: char) -> bool {
    ('\u{E0020}'..='\u{E007F}').contains(&c)
}

/// A tag digit or a tag small letter: what a flag tag sequence spells its region with.
fn is_tag_spec(c: char) -> bool {
    ('\u{E0030}'..='\u{E0039}').contains(&c) || ('\u{E0061}'..='\u{E007A}').contains(&c)
}

/// Whether text may be shown on a public page as it is: no control character (Cc), and no format
/// character (Cf) except in an emoji: a zero width joiner between two emoji (a family, a
/// rainbow flag), and tags in a flag tag sequence (black flag, tag digits or small letters, then
/// cancel tag: the flag of England). Every other Cf, a lone or misplaced joiner or tag included,
/// is refused: bidi overrides and isolates, zero-width spaces, the byte order mark.
pub fn is_shown(s: &str) -> bool {
    let c: Vec<char> = s.chars().collect();
    let mut i = 0;
    while i < c.len() {
        let ch = c[i];
        if ch.is_control() {
            return false;
        }
        if ch == BLACK_FLAG && c.get(i + 1).copied().is_some_and(is_tag) {
            // The tags after it must be a whole flag tag sequence.
            let mut j = i + 1;
            while c.get(j).copied().is_some_and(is_tag_spec) {
                j += 1;
            }
            if j == i + 1 || c.get(j) != Some(&CANCEL_TAG) {
                return false;
            }
            i = j + 1;
            continue;
        }
        if ch == ZWJ {
            let before = i.checked_sub(1).map(|b| c[b]);
            if !(before.is_some_and(ends_emoji)
                && c.get(i + 1).copied().is_some_and(is_pictographic))
            {
                return false;
            }
        } else if is_format(ch) {
            return false;
        }
        i += 1;
    }
    true
}

/// A pitch or reason: 1–120 characters, none of them a control character.
fn is_line(s: &str) -> bool {
    (1..=120).contains(&s.chars().count()) && !s.chars().any(char::is_control)
}

/// Reads a frame's `record` for the event's `arena`: `None` (the frame is `malformed`) unless it
/// has every member, each of its type and range, and names that arena.
pub fn arena_record(record: &Map<String, Value>, arena: &str) -> Option<ArenaRecord> {
    let text = |k: &str| record.get(k).and_then(Value::as_str);
    let name = text("name").filter(|n| *n == arena && is_requestable_name(n))?;
    let owner = text("owner").filter(|o| is_event_name(o))?;
    let state = text("state").filter(|s| ARENA_STATES.contains(s))?;
    let template = text("template").filter(|t| is_requestable_name(t))?;
    let pitch = text("pitch").filter(|p| is_line(p))?;
    let reason = match record.get("reason")? {
        Value::Null => None,
        Value::String(r) if (1..=120).contains(&r.chars().count()) => Some(r.clone()),
        _ => return None,
    };
    // Since 0.10.0: 1–16 player names in lower case, none twice; left out when there are none.
    let comods = match record.get("comods") {
        None => Vec::new(),
        Some(v) => {
            let list = v.as_array()?;
            if !(1..=COMODS_MAX).contains(&list.len()) {
                return None;
            }
            let mut names: Vec<String> = Vec::with_capacity(list.len());
            for n in list {
                let n = n.as_str().filter(|n| is_event_name(n))?;
                if names.iter().any(|m| m == n) {
                    return None;
                }
                names.push(n.to_owned());
            }
            names
        }
    };
    Some(ArenaRecord {
        name: name.to_owned(),
        owner: owner.to_owned(),
        state: state.to_owned(),
        template: template.to_owned(),
        pitch: pitch.to_owned(),
        reason,
        comods,
    })
}

/// The most of a `change` the site keeps, serialized; a longer one is cut to what fits.
pub const CHANGE_MAX: usize = 4096;

/// What the site keeps of a `changed` event's `change`: only the members the spec gives each
/// `what`, each of its type and bounded, so the public log shows the summary and nothing else a
/// zone might add. Never a file's contents (the spec gives none).
pub fn change_summary(change: &Map<String, Value>) -> Value {
    let what = change.get("what").and_then(Value::as_str).unwrap_or("");
    let short = |v: Option<&Value>, max: usize| -> Value {
        match v.and_then(Value::as_str) {
            Some(t) => Value::String(t.chars().take(max).collect()),
            None => Value::Null,
        }
    };
    let file = |m: &Map<String, Value>| -> Map<String, Value> {
        let mut o = Map::new();
        o.insert("name".into(), short(m.get("name"), 64));
        if let Some(n) = m.get("size").and_then(Value::as_u64) {
            o.insert("size".into(), n.into());
        }
        if let Some(h) = m
            .get("sha256")
            .and_then(Value::as_str)
            .filter(|h| is_hex64(h))
        {
            o.insert("sha256".into(), h.into());
        }
        o
    };
    let mut out = Map::new();
    out.insert("what".into(), what.into());
    match what {
        "settings" => {
            let list: Vec<Value> = change
                .get("settings")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_object)
                .take(64)
                .map(|s| {
                    let mut o = Map::new();
                    o.insert("section".into(), short(s.get("section"), 64));
                    o.insert("key".into(), short(s.get("key"), 64));
                    o.insert("value".into(), short(s.get("value"), 120));
                    Value::Object(o)
                })
                .collect();
            out.insert("settings".into(), Value::Array(list));
        }
        "map" | "file_added" | "file_removed" => out.extend(file(change)),
        "pack" => {
            let pack = match change.get("pack").and_then(Value::as_object) {
                Some(p) => {
                    let mut o = Map::new();
                    o.insert("id".into(), short(p.get("id"), 64));
                    o.insert("version".into(), short(p.get("version"), 32));
                    if let Some(h) = p
                        .get("sha256")
                        .and_then(Value::as_str)
                        .filter(|h| is_hex64(h))
                    {
                        o.insert("sha256".into(), h.into());
                    }
                    Value::Object(o)
                }
                None => Value::Null,
            };
            out.insert("pack".into(), pack);
        }
        "feature_installed" | "feature_removed" => {
            out.insert("id".into(), short(change.get("id"), 128));
            if what == "feature_installed" {
                out.insert("version".into(), short(change.get("version"), 32));
            }
        }
        "feature_settings" => {
            out.insert("id".into(), short(change.get("id"), 128));
        }
        "bots" => {
            // The bots added, removed and given a new team or priority (names of 1–20 printable
            // characters), and each match size set, as the zone listed them.
            let names = |k: &str| -> Value {
                let list: Vec<Value> = change
                    .get(k)
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .filter(|n| {
                        (1..=20).contains(&n.len()) && n.bytes().all(|c| (0x20..=0x7e).contains(&c))
                    })
                    .take(16)
                    .map(|n| Value::String(n.to_owned()))
                    .collect();
                Value::Array(list)
            };
            for k in ["added", "removed", "set"] {
                out.insert(k.into(), names(k));
            }
            let matches: Vec<Value> = change
                .get("matches")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_object)
                .filter_map(|m| {
                    let team = m.get("team")?.as_u64().filter(|t| *t <= 9999)?;
                    let size = m.get("size")?.as_u64().filter(|s| *s <= 16)?;
                    let mut o = Map::new();
                    o.insert("team".into(), team.into());
                    o.insert("size".into(), size.into());
                    Some(Value::Object(o))
                })
                .take(16)
                .collect();
            out.insert("matches".into(), Value::Array(matches));
        }
        "comods" => {
            // The co-moderator added or removed (zone-link 0.10.0), a player name in lower case.
            for k in ["added", "removed"] {
                if let Some(n) = change
                    .get(k)
                    .and_then(Value::as_str)
                    .filter(|n| is_event_name(n))
                {
                    out.insert(k.into(), Value::String(n.to_owned()));
                }
            }
        }
        // The control ops (zone-link 0.16.0): counts and flags only, never the invite list or
        // the messages' text.
        "privacy" => {
            let privacy = change
                .get("privacy")
                .and_then(Value::as_str)
                .filter(|p| ["open", "invite", "hidden"].contains(p));
            if let Some(p) = privacy {
                out.insert("privacy".into(), p.into());
            }
            if let Some(n) = change
                .get("invited")
                .and_then(Value::as_u64)
                .filter(|n| *n <= 1000)
            {
                out.insert("invited".into(), n.into());
            }
        }
        "restart" => {
            // When the restart is set for, or `null` when one was cancelled.
            let at = change.get("at").and_then(Value::as_u64);
            out.insert("at".into(), at.map_or(Value::Null, Value::from));
        }
        // The owner script ops (zone-link 0.27.0): which script, its source's hash and whether
        // it is enabled, never the source. A wipe (`script_data`) keeps only `what`, as any
        // other kind does.
        "script" => {
            let name = change
                .get("script")
                .and_then(Value::as_str)
                .filter(|n| is_script_name(n));
            if let Some(n) = name {
                out.insert("script".into(), n.into());
            }
            let sha = change
                .get("sha256")
                .and_then(Value::as_str)
                .filter(|h| is_hex64(h));
            out.insert("sha256".into(), sha.map_or(Value::Null, Value::from));
            if let Some(e) = change.get("enabled").and_then(Value::as_bool) {
                out.insert("enabled".into(), e.into());
            }
        }
        // The owner zone pack looks (zone-link 0.41.0): which pack, and the names of the look
        // values set or removed, never their text: at most 64 names of at most 48 characters. With
        // plain ASCII names that always fits in [`CHANGE_MAX`] with its `pack_id`; names that
        // serialize longer (escaped or non-ASCII characters) can pass it, and the guard below
        // then keeps only `what`.
        "zone_pack" => {
            out.insert("pack_id".into(), short(change.get("pack_id"), 128));
            let mut keys: Vec<String> = change
                .get("settings")
                .and_then(Value::as_object)
                .into_iter()
                .flat_map(|m| m.keys())
                .filter(|k| !k.is_empty())
                .map(|k| k.chars().take(48).collect())
                .collect();
            keys.sort();
            keys.dedup();
            keys.truncate(64);
            out.insert(
                "keys".into(),
                Value::Array(keys.into_iter().map(Value::String).collect()),
            );
        }
        // The owner timers (zone-link 0.32.0): how many the arena has now.
        "timers" => {
            if let Some(n) = change
                .get("timers")
                .and_then(Value::as_u64)
                .filter(|n| *n <= 16)
            {
                out.insert("timers".into(), n.into());
            }
        }
        "messages" => {
            if let Some(g) = change.get("greeting").and_then(Value::as_bool) {
                out.insert("greeting".into(), g.into());
            }
            if let Some(n) = change
                .get("timed")
                .and_then(Value::as_u64)
                .filter(|n| *n <= 16)
            {
                out.insert("timed".into(), n.into());
            }
        }
        _ => {}
    }
    let v = Value::Object(out);
    if v.to_string().len() > CHANGE_MAX {
        // Settings (64 long values) and a zone pack look with long escaped or non-ASCII names can
        // get here; keep what changed, not the values or names.
        let mut o = Map::new();
        o.insert("what".into(), what.into());
        return Value::Object(o);
    }
    v
}

/// A requestable arena name (spec "Names"): 1–15 of `a–z 0–9 -`, starting with a letter, not
/// ending in a digit or `-`, with no `--`.
pub fn is_requestable_name(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=15).contains(&b.len())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
        && b[0].is_ascii_lowercase()
        && !b[b.len() - 1].is_ascii_digit()
        && b[b.len() - 1] != b'-'
        && !s.contains("--")
}

/// A player name as an arena event carries it: a [`is_name`] with no upper-case `A`–`Z`.
fn is_event_name(s: &str) -> bool {
    is_name(s) && !s.bytes().any(|c| c.is_ascii_uppercase())
}

/// Reads an `arena_event` frame's `event`: `None` (the frame is `malformed`) unless it has every
/// member, each of its type and range. Other members are ignored. Whether `reason` is null is not
/// checked against `kind`, as the spec says.
pub fn arena_event(event: &Map<String, Value>) -> Option<ArenaEvent> {
    let text = |k: &str| event.get(k).and_then(Value::as_str);
    let nullable = |k: &str, ok: &dyn Fn(&str) -> bool| -> Option<Option<String>> {
        match event.get(k)? {
            Value::Null => Some(None),
            Value::String(v) if ok(v) => Some(Some(v.clone())),
            _ => None,
        }
    };
    let seq = event.get("seq")?.as_u64().filter(|n| *n >= 1)?;
    let at = event.get("at")?.as_u64()?;
    let arena = text("arena").filter(|a| is_requestable_name(a))?;
    let kind = text("kind").filter(|k| ARENA_EVENT_KINDS.contains(k))?;
    let owner = text("owner").filter(|o| is_event_name(o))?;
    let by = nullable("by", &is_event_name)?;
    let reason = nullable("reason", &|r: &str| (1..=120).contains(&r.chars().count()))?;
    // Since 0.4.0 a `changed` event says what changed; with any other kind `change` is ignored.
    let change = if kind == "changed" {
        let c = event.get("change")?.as_object()?;
        // Since 0.6.0 any well-formed `what` is accepted, so a newer kind never costs the site an
        // arena's record or state; only a missing or malformed one makes the frame malformed.
        if !is_change_what(c.get("what")?.as_str()?) {
            return None;
        }
        Some(change_summary(c))
    } else {
        None
    };
    Some(ArenaEvent {
        seq,
        at,
        arena: arena.to_owned(),
        kind: kind.to_owned(),
        owner: owner.to_owned(),
        by,
        reason,
        change,
    })
}

/// An identifier: 1–64 of `A–Z a–z 0–9 _ -`.
pub fn is_identifier(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// A player name: 1–24 characters, no control character.
pub fn is_name(s: &str) -> bool {
    (1..=NAME_MAX).contains(&s.chars().count()) && !s.chars().any(char::is_control)
}

/// The longest player name a frame may carry, in characters. Zones keep names longer than a site
/// account's pilot names (up to 23 on oss-server), so this is the spec's bound, not the site's.
pub const NAME_MAX: usize = 24;

/// A script name (zone-link 0.27.0): `game`, or 1–32 of `a`–`z`, `0`–`9`, `_` and `-` starting
/// with a letter, as results write it, in lower case.
fn is_script_name(s: &str) -> bool {
    (1..=32).contains(&s.len())
        && s.starts_with(|c: char| c.is_ascii_lowercase())
        && s.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_' || c == b'-')
}

fn is_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn is_code(s: &str) -> bool {
    s.len() == 8 && s.bytes().all(|b| ALPHABET.contains(&b))
}

fn is_error(e: &ErrorObj) -> bool {
    let mut b = e.code.bytes();
    b.next().is_some_and(|c| c.is_ascii_lowercase())
        && b.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
}

fn short(s: &str) -> bool {
    (1..=64).contains(&s.chars().count())
}

impl Frame {
    fn valid(&self) -> bool {
        match self {
            Frame::Hello {
                software,
                zone_id,
                claim,
                ..
            } => {
                short(&software.name)
                    && short(&software.version)
                    && match (zone_id, claim) {
                        (Some(z), None) => is_identifier(z),
                        (None, Some(c)) => {
                            is_code(&c.code) && c.name.as_deref().is_none_or(is_name)
                        }
                        _ => false,
                    }
            }
            Frame::Challenge { nonce } => is_hex64(nonce),
            Frame::Auth { proof } => is_hex64(proof),
            Frame::Welcome {
                zone_id,
                secret,
                binding,
            } => {
                is_identifier(zone_id)
                    && is_hex64(secret)
                    && binding.as_deref().is_none_or(is_identifier)
            }
            Frame::Ready {
                zone_id,
                arena_after,
                ..
            } => is_identifier(zone_id) && arena_after.is_none_or(|n| n <= MAX_SAFE_INT),
            Frame::Bind {
                reference,
                code,
                name,
            } => is_identifier(reference) && is_code(code) && is_name(name),
            Frame::Bound { reference, binding } => {
                is_identifier(reference) && is_identifier(binding)
            }
            Frame::BindFailed { reference, error } => is_identifier(reference) && is_error(error),
            Frame::Unbind { binding } => is_identifier(binding),
            Frame::Req {
                id, binding, op, ..
            } => is_identifier(id) && is_identifier(binding) && !op.is_empty(),
            Frame::Res { id, ok, error } => {
                is_identifier(id)
                    && match (ok, error) {
                        (Some(_), None) => true,
                        (None, Some(e)) => is_error(e),
                        _ => false,
                    }
            }
            Frame::Progress { id, stage } => is_identifier(id) && STAGES.contains(&stage.as_str()),
            Frame::Error { error } => is_error(error),
            Frame::ArenaEvent { event, record } => arena_event(event).is_some_and(|e| {
                record
                    .as_ref()
                    .is_none_or(|r| arena_record(r, &e.arena).is_some())
            }),
            Frame::Unlink | Frame::Revoked => true,
        }
    }

    /// The frame as JSON text.
    pub fn to_text(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
}

/// The largest whole number JSON carries exactly (2^53 − 1), the bound of `arena_after`.
pub const MAX_SAFE_INT: u64 = 9_007_199_254_740_991;

/// Parses one frame as a receiver does, with a limit of `max_bytes`.
pub fn parse_frame(text: &str, max_bytes: usize) -> Result<Frame, FrameError> {
    if text.len() > max_bytes {
        return Err(FrameError::Oversize);
    }
    let v: Value = serde_json::from_str(text).map_err(|_| FrameError::Malformed)?;
    let ty = v
        .as_object()
        .and_then(|o| o.get("type"))
        .and_then(Value::as_str)
        .ok_or(FrameError::Malformed)?;
    if !TYPES.contains(&ty) {
        return Err(FrameError::UnknownType);
    }
    let f: Frame = serde_json::from_value(v).map_err(|_| FrameError::Malformed)?;
    if !f.valid() {
        return Err(FrameError::Malformed);
    }
    Ok(match f {
        // Only the members the spec defines: an event's `change` only with `changed`, and as
        // the zone sent it (the store keeps [`change_summary`] of it).
        Frame::ArenaEvent { event, record } => {
            let keep = |m: &Map<String, Value>, keys: &[&str]| -> Map<String, Value> {
                keys.iter()
                    .filter_map(|k| m.get(*k).map(|v| ((*k).to_owned(), v.clone())))
                    .collect()
            };
            let mut e = keep(
                &event,
                &["seq", "at", "arena", "kind", "owner", "by", "reason"],
            );
            if event.get("kind").and_then(Value::as_str) == Some("changed")
                && let Some(c) = event.get("change")
            {
                e.insert("change".into(), c.clone());
            }
            Frame::ArenaEvent {
                event: e,
                record: record.map(|r| {
                    keep(
                        &r,
                        &[
                            "name", "owner", "state", "template", "pitch", "reason", "comods",
                        ],
                    )
                }),
            }
        }
        f => f,
    })
}

/// Puts a code in normal form, or `None` if it is not a code.
pub fn normalize_code(code: &str) -> Option<String> {
    let out: String = code
        .chars()
        .filter(|c| *c != ' ' && *c != '-')
        .map(|c| match c.to_ascii_uppercase() {
            'O' => '0',
            'I' | 'L' => '1',
            c => c,
        })
        .collect();
    is_code(&out).then_some(out)
}

/// The proof: HMAC-SHA256 keyed with the secret over
/// `"zone-link/1 auth\n" + zone_id + "\n" + nonce`, in lower-case hex.
pub fn auth_proof(secret: &[u8], zone_id: &str, nonce: &str) -> String {
    use hmac::{KeyInit, Mac};
    let mut mac = <hmac::Hmac<sha2::Sha256> as KeyInit>::new_from_slice(secret)
        .expect("HMAC takes a key of any length");
    mac.update(b"zone-link/1 auth\n");
    mac.update(zone_id.as_bytes());
    mac.update(b"\n");
    mac.update(nonce.as_bytes());
    hex(&mac.finalize().into_bytes())
}

/// Lower-case hex.
pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// Decodes 64 hex digits into 32 bytes.
pub fn unhex32(s: &str) -> Option<[u8; 32]> {
    if !is_hex64(s) {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// What a zone reports in `zone_info`, with the scope `features`, for resolving feature bundles
/// against it (spec 0.2.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ZoneFacts {
    /// The Lua server module API version it implements.
    pub server_api: String,
    /// Native capability name → version.
    pub capabilities: std::collections::BTreeMap<String, u64>,
    /// Every module it runs → the installed feature whose module it is, or `None`.
    pub modules: std::collections::BTreeMap<String, Option<String>>,
}

fn is_part(p: &str) -> bool {
    !p.is_empty()
        && p.len() <= 5
        && p.bytes().all(|b| b.is_ascii_digit())
        && !(p.len() > 1 && p.starts_with('0'))
        && p.parse::<u32>().is_ok_and(|n| n <= 65535)
}

/// A version, `major.minor.patch`.
pub fn is_version(s: &str) -> bool {
    let parts: Vec<&str> = s.split('.').collect();
    parts.len() == 3 && parts.iter().all(|p| is_part(p))
}

fn is_lower_name(s: &str, max: usize, dot: bool) -> bool {
    (1..=max).contains(&s.len())
        && s.bytes().all(|b| {
            b.is_ascii_lowercase()
                || b.is_ascii_digit()
                || b == b'_'
                || b == b'-'
                || (dot && b == b'.')
        })
}

/// The spec's `zone_facts`: the three members of a `zone_info` result, `Ok(None)` when the zone
/// sends none of them, and `Malformed` when it sends some, or any is invalid. A site treats
/// `Malformed` as not reported.
pub fn zone_facts(info: &Map<String, Value>) -> Result<Option<ZoneFacts>, FrameError> {
    let members = ["server_api", "capabilities", "modules"].map(|k| info.get(k));
    if members.iter().all(Option::is_none) {
        return Ok(None);
    }
    let [Some(api), Some(caps), Some(mods)] = members else {
        return Err(FrameError::Malformed);
    };
    let server_api = api
        .as_str()
        .filter(|s| is_version(s))
        .ok_or(FrameError::Malformed)?
        .to_owned();
    let mut capabilities = std::collections::BTreeMap::new();
    for (k, v) in caps.as_object().ok_or(FrameError::Malformed)? {
        let n = v.as_u64().filter(|n| (1..=65535).contains(n));
        match n {
            Some(n) if is_lower_name(k, 32, false) => capabilities.insert(k.clone(), n),
            _ => return Err(FrameError::Malformed),
        };
    }
    let mut modules = std::collections::BTreeMap::new();
    for (k, v) in mods.as_object().ok_or(FrameError::Malformed)? {
        let owner = match v {
            Value::Null => None,
            Value::String(f) if is_lower_name(f, 64, true) => Some(f.clone()),
            _ => return Err(FrameError::Malformed),
        };
        if !is_lower_name(k, 32, false) {
            return Err(FrameError::Malformed);
        }
        modules.insert(k.clone(), owner);
    }
    Ok(Some(ZoneFacts {
        server_api,
        capabilities,
        modules,
    }))
}
