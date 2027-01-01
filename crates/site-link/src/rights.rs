//! `my_rights` (spec `zone-link` 0.28.0, "Staff levels and scopes"; an entry's `staff` since
//! 0.34.0): what a binding's player may do in a zone, as the zone decides it at that request.
//!
//! The site keeps no copy of anyone's rights and asks again rather than remember an answer: a
//! later request is checked afresh by the zone, whatever this one said. So [`parse`] only reads
//! what the zone sent, and trusts nothing beyond it: a level, a source or a record state it does
//! not know reads as unknown (`null`), and a capability name it does not know is dropped. A
//! capability in the answer never makes an op succeed; the zone still decides each request.

use std::collections::BTreeMap;

use serde::Serialize;
use serde_json::{Map, Value};

use crate::proto::ARENA_STATES;

/// The op's name.
pub const OP: &str = "my_rights";

/// The most `arenas` entries a `my_rights` answer may have. A zone is untrusted and a `res` frame
/// may be up to 4 MiB, room for tens of thousands of small entries; no player has an arena group
/// or a record in anywhere near this many arenas, so a longer list is not a `my_rights` result.
pub const MAX_ARENAS: usize = 4096;

/// The capabilities the spec names (its "Capabilities" table), in byte order. Only these are
/// read from an answer.
pub const CAPABILITIES: &[&str] = &[
    "arena_bots",
    "arena_comods",
    "arena_controls",
    "arena_features",
    "arena_privacy",
    "arena_scripts",
    "arena_settings",
    "arena_upload",
    "zonelink_arena",
    "zonelink_arenas",
    "zonelink_features",
    "zonelink_link",
    "zonelink_zone",
];

/// The capabilities the spec makes zone-wide only: they count only in the zone-wide group, so a
/// staff list line never gives them ([`StaffRights`]).
pub const ZONE_WIDE_ONLY: &[&str] = &[
    "zonelink_arenas",
    "zonelink_features",
    "zonelink_link",
    "zonelink_zone",
];

/// A staff level, lowest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    /// Every player.
    Default,
    /// Moderators.
    Mod,
    /// Super moderators.
    Smod,
    /// The zone's operators.
    Sysop,
}

impl Level {
    /// The level the spec calls `s`, if it is one.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "default" => Level::Default,
            "mod" => Level::Mod,
            "smod" => Level::Smod,
            "sysop" => Level::Sysop,
            _ => return None,
        })
    }
}

/// Where an arena's effective group comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// The zone-wide group, which outranks the arena group.
    Zone,
    /// The staff list's entry for the arena.
    Staff,
    /// The arena's record: its owner.
    Owner,
    /// The arena's record: one of its co-mods.
    Comod,
}

impl Source {
    /// The source the spec calls `s`, if it is one.
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "zone" => Source::Zone,
            "staff" => Source::Staff,
            "owner" => Source::Owner,
            "comod" => Source::Comod,
            _ => return None,
        })
    }
}

/// The player's zone-wide group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ZoneRights {
    /// The group's name, as the zone gave it.
    pub group: String,
    /// Its level, or `None` when the zone gave one the site does not know.
    pub level: Option<Level>,
    /// The capabilities it has that the spec names, in byte order.
    pub capabilities: Vec<String>,
}

/// The name an `arenas` entry uses for the staff list's entry of a zone's public arenas (whose
/// names are all digits), since zone-link 0.28.1.
pub const PUBLIC: &str = "(public)";

/// The staff list's line for the player for an arena, on its own (since zone-link 0.34.0).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StaffRights {
    /// The line's group, as the zone gave it.
    pub group: String,
    /// Its level, or `None` when the zone gave one the site does not know.
    pub level: Option<Level>,
    /// The capabilities the spec names that the group gives in an arena, in byte order; never one
    /// of [`ZONE_WIDE_ONLY`].
    pub capabilities: Vec<String>,
}

/// One arena where the player has an arena group or a record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ArenaRights {
    /// The arena's name, in lower case. Since zone-link 0.28.1 an entry from the staff list names
    /// the base name it covers (`duel` for `duel2` too), or [`PUBLIC`] for the public arenas; an
    /// entry from a record names exactly that arena.
    pub arena: String,
    /// The player's effective group there.
    pub group: String,
    /// Its level, or `None` when unknown.
    pub level: Option<Level>,
    /// Where that group comes from, or `None` when unknown.
    pub from: Option<Source>,
    /// The state of the arena's record when the player owns it or co-moderates it, else `None`
    /// (also for a state the site does not know).
    pub record: Option<String>,
    /// The staff list's line for the player for this arena on its own (since zone-link 0.34.0):
    /// `Some(Some(_))` when there is one, `Some(None)` when the zone says there is none (`null`),
    /// and `None`, left out when written, when the zone did not say: a zone before 0.34.0, or a
    /// member that is not a line. An entry's `staff` also holds in the arena's numbered copies,
    /// where a record does not count: in a copy that has no entry of its own, what holds is the
    /// zone-wide capabilities together with this line's. When it is unknown, a page can't tell
    /// what holds in a copy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub staff: Option<Option<StaffRights>>,
    /// Every capability the spec names that holds for an op naming this arena, in byte order.
    pub capabilities: Vec<String>,
}

/// A `my_rights` result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MyRights {
    /// The zone-wide group.
    pub zone: ZoneRights,
    /// The arenas with an arena group or a record, sorted by name, none twice.
    pub arenas: Vec<ArenaRights>,
}

impl MyRights {
    /// The entry named exactly `arena` (any case; [`PUBLIC`] for the public arenas' staff entry),
    /// if the answer has one. It does not map a numbered copy to its base name: the zone decides
    /// which entry holds where.
    pub fn arena(&self, arena: &str) -> Option<&ArenaRights> {
        let arena = arena.to_ascii_lowercase();
        self.arenas.iter().find(|a| a.arena == arena)
    }
}

/// Reads a `my_rights` result: `None` when it is not one (no `zone` object with a group name and
/// a capability list, no `arenas` list, or one longer than [`MAX_ARENAS`]). An arena entry that
/// is not one (no arena name, no group name or no capability list) is left out, as are a second
/// entry for the same arena (the first stands) and capability names the spec does not have. An
/// entry's `staff` that is neither `null` nor a line (an object with a group name and a capability
/// list) is read as not given, and a zone-wide-only capability in a line is left out. Other
/// members are ignored. The work is `O(n log n)` in the number of entries.
pub fn parse(ok: &Map<String, Value>) -> Option<MyRights> {
    let zone = ok.get("zone")?.as_object()?;
    let zone = ZoneRights {
        group: group(zone)?,
        level: level(zone),
        capabilities: capabilities(zone)?,
    };
    let list = ok.get("arenas")?.as_array()?;
    if list.len() > MAX_ARENAS {
        return None;
    }
    let mut arenas: BTreeMap<String, ArenaRights> = BTreeMap::new();
    for entry in list {
        let Some(a) = entry.as_object().and_then(arena) else {
            continue;
        };
        arenas.entry(a.arena.clone()).or_insert(a);
    }
    Some(MyRights {
        zone,
        arenas: arenas.into_values().collect(),
    })
}

fn arena(entry: &Map<String, Value>) -> Option<ArenaRights> {
    let name = entry
        .get("arena")?
        .as_str()
        .filter(|n| *n == PUBLIC || is_arena_name(n))?
        .to_ascii_lowercase();
    Some(ArenaRights {
        arena: name,
        group: group(entry)?,
        level: level(entry),
        from: entry
            .get("from")
            .and_then(Value::as_str)
            .and_then(Source::parse),
        record: entry
            .get("record")
            .and_then(Value::as_str)
            .filter(|s| ARENA_STATES.contains(s))
            .map(str::to_owned),
        staff: entry.get("staff").and_then(staff),
        capabilities: capabilities(entry)?,
    })
}

/// An entry's `staff` member: `Some(None)` for `null`, `Some(Some(_))` for a line, `None` for
/// anything else.
fn staff(v: &Value) -> Option<Option<StaffRights>> {
    if v.is_null() {
        return Some(None);
    }
    let m = v.as_object()?;
    let mut caps = capabilities(m)?;
    caps.retain(|c| !ZONE_WIDE_ONLY.contains(&c.as_str()));
    Some(Some(StaffRights {
        group: group(m)?,
        level: level(m),
        capabilities: caps,
    }))
}

/// An arena name (spec "Operations"): 1–15 of `A`–`Z`, `a`–`z`, `0`–`9` and `-`.
fn is_arena_name(s: &str) -> bool {
    (1..=15).contains(&s.len()) && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
}

/// A group's name: 1–64 characters, none of them a control character.
fn group(m: &Map<String, Value>) -> Option<String> {
    m.get("group")?
        .as_str()
        .filter(|g| (1..=64).contains(&g.chars().count()) && !g.chars().any(char::is_control))
        .map(str::to_owned)
}

fn level(m: &Map<String, Value>) -> Option<Level> {
    m.get("level")
        .and_then(Value::as_str)
        .and_then(Level::parse)
}

/// The list's names the spec has, in byte order, none twice; `None` when it is not a list.
fn capabilities(m: &Map<String, Value>) -> Option<Vec<String>> {
    let mut caps: Vec<String> = m
        .get("capabilities")?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .filter(|c| CAPABILITIES.contains(c))
        .map(str::to_owned)
        .collect();
    caps.sort();
    caps.dedup();
    Some(caps)
}
