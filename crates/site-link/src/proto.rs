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
    },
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
];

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
    Some(ArenaEvent {
        seq,
        at,
        arena: arena.to_owned(),
        kind: kind.to_owned(),
        owner: owner.to_owned(),
        by,
        reason,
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
            Frame::Ready { zone_id } => is_identifier(zone_id),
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
            Frame::ArenaEvent { event } => arena_event(event).is_some(),
            Frame::Unlink | Frame::Revoked => true,
        }
    }

    /// The frame as JSON text.
    pub fn to_text(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
}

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
    if f.valid() {
        Ok(f)
    } else {
        Err(FrameError::Malformed)
    }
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
