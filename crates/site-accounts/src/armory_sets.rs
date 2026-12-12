//! Wearing Armory items: slots, sets and single icons.
//!
//! - **Slots.** What an account wears in place of the stock graphics, for the website's previews
//!   (and later a client). A slot is a ship, `ship` 1 to 8, holding a graphic kept as one of the
//!   `ship1`–`ship8` sheets (all eight are the same 360×144 layout, so any ship sheet goes on any
//!   ship), or a sheet kind holding a graphic of that sheet (or a banner, for `banner`). The kinds
//!   a ship's own shots wear ([`PER_SHIP`]) hold one item for every ship (`ship` 0) and one for
//!   each ship over it; every other kind holds one, for every ship. The sheet of all eight ships
//!   (`ships`), maps, tilesets, game modes and map objects are not worn.
//! - **Sets.** Named groups of an account's items ("Money": coins as bullets, bags as bombs), each
//!   item in at most one set, in the order it was put in. [`Accounts::apply_set`] wears a set: each
//!   graphic on its kind, each ship on the ship chosen for it (at first ships 1, 2, 3… in set
//!   order), single icons over the sheet last. Its plan says first what each step replaces.
//! - **Single icons.** An item of the HUD icons sheet (`icons`, 26×24 cells, 9 to a row, 54 in
//!   all) may hold only some of its cells ([`Accounts::set_armory_cells`]). Worn
//!   ([`Accounts::wear_patch`]), it goes over whatever icons sheet is in use and changes only its
//!   cells; any number are worn at once, and wearing one takes off any worn one that holds one of
//!   the same cells, so every cell has one answer.
//!
//! Rewritten from the maintainer's Dare zone Shipyard and Armory (slots, sets and patches), for
//! the site's own Armory.

use std::collections::{BTreeMap, BTreeSet};

use crate::error::Error;
use crate::store::{ArmoryRow, Tx};
use crate::{Accounts, secret};

/// The kinds a ship's own shots wear: one item for every ship, and one per ship over it.
pub const PER_SHIP: [&str; 4] = ["bullets", "bombs", "mines", "shrapnel"];
/// The slot every ship sheet goes on.
pub const SHIP_SLOT: &str = "ship";
/// How many ships there are.
pub const SHIPS: i64 = 8;
/// The game's names for ships 1 to 8.
pub const SHIP_NAMES: [&str; 8] = [
    "Warbird",
    "Javelin",
    "Spider",
    "Leviathan",
    "Terrier",
    "Weasel",
    "Lancaster",
    "Shark",
];
/// The sheet whose items may hold single icons.
pub const CELL_SHEET: &str = "icons";
/// How many cells the icons sheet has.
pub const CELLS: u16 = 54;
/// The most sets one account keeps.
pub const SETS_PER_ACCOUNT: usize = 50;
/// The longest name a set may have, in characters.
pub const SET_NAME_MAX: usize = 40;

/// One filled slot.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Slot {
    /// `ship`, a sheet kind, or `banner`.
    pub slot: String,
    /// 0 for every ship; 1 to 8 for one ship.
    pub ship: i64,
    /// The item worn there.
    pub item: String,
}

/// A worn single-icon item.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Patch {
    /// The item.
    pub item: String,
    /// The cells it changes.
    pub cells: Vec<u16>,
}

/// What an account wears: its slots, and its single icons in the order they were put on (later
/// on top). `cells` lists every single-icon item the account keeps, worn or not.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Wearing {
    /// The filled slots.
    pub slots: Vec<Slot>,
    /// The worn single icons.
    pub patches: Vec<Patch>,
    /// Every single-icon item's cells, by item id.
    pub cells: BTreeMap<String, Vec<u16>>,
}

/// A set and its items, in the order they were put in.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Set {
    /// Its id.
    pub id: String,
    /// Its name.
    pub name: String,
    /// When it was made (Unix seconds).
    pub created_at: i64,
    /// Its items' ids.
    pub items: Vec<String>,
}

/// One thing applying a set does.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Step {
    /// The item.
    pub item: String,
    /// Its name.
    pub name: String,
    /// The slot it goes on (`icons` for a single icon, which goes over it).
    pub slot: String,
    /// The ship (0: every ship).
    pub ship: i64,
    /// A single icon, worn over the sheet rather than in its place.
    pub over: bool,
    /// The items it takes off (by id).
    pub replaces: Vec<String>,
    /// Already worn there: nothing changes.
    pub same: bool,
}

/// An item of a set that is not worn, and why.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Skipped {
    /// The item.
    pub item: String,
    /// Its name.
    pub name: String,
    /// Why, in a sentence.
    pub why: String,
}

/// What applying a set does (or did).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Plan {
    /// The steps, whole sheets first, then single icons.
    pub steps: Vec<Step>,
    /// The items left out.
    pub skipped: Vec<Skipped>,
    /// Whether it was carried out (false for a preview).
    pub applied: bool,
}

fn bad(why: impl Into<String>) -> Error {
    Error::InvalidItem(why.into())
}

/// The slot an item goes on, or why it isn't worn.
pub fn slot_of(row: &ArmoryRow) -> Result<String, String> {
    match (row.kind.as_str(), row.sheet.as_deref()) {
        ("banner", _) => Ok("banner".into()),
        ("graphic", Some("ships")) => {
            Err("The sheet of all eight ships isn't worn: keep each ship as its own sheet.".into())
        }
        ("graphic", Some(s)) if ship_sheet(s) => Ok(SHIP_SLOT.into()),
        ("graphic", Some(s)) => Ok(s.into()),
        ("mapobject", _) => Err("Map objects aren't worn: a zone places them on a map.".into()),
        (k, _) => Err(format!("A {k} isn't worn.")),
    }
}

fn ship_sheet(s: &str) -> bool {
    s.strip_prefix("ship")
        .and_then(|n| n.parse::<i64>().ok())
        .is_some_and(|n| (1..=SHIPS).contains(&n) && s.len() == 5)
}

/// Whether `ship` is allowed on `slot`.
pub fn check_ship(slot: &str, ship: i64) -> Result<(), Error> {
    if slot == SHIP_SLOT {
        return if (1..=SHIPS).contains(&ship) {
            Ok(())
        } else {
            Err(bad("Choose a ship from 1 to 8."))
        };
    }
    if PER_SHIP.contains(&slot) {
        return if (0..=SHIPS).contains(&ship) {
            Ok(())
        } else {
            Err(bad("Choose every ship (0), or a ship from 1 to 8."))
        };
    }
    if ship != 0 {
        return Err(bad(format!("{slot} looks the same for every ship.")));
    }
    Ok(())
}

/// Cells as kept: "13,23".
fn cells_text(cells: &[u16]) -> String {
    cells
        .iter()
        .map(u16::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

/// "13,23" as cells.
fn parse_cells(text: &str) -> Vec<u16> {
    text.split(',').filter_map(|c| c.parse().ok()).collect()
}

/// A set's name as kept: trimmed, 1 to [`SET_NAME_MAX`] characters, no control characters.
pub fn set_name(input: &str) -> Result<String, Error> {
    let name = input.trim();
    if name.is_empty() {
        return Err(bad("Give the set a name."));
    }
    if name.chars().any(char::is_control) {
        return Err(bad("A set's name is plain text on one line."));
    }
    if name.chars().count() > SET_NAME_MAX {
        return Err(bad(format!(
            "A set's name is at most {SET_NAME_MAX} characters."
        )));
    }
    Ok(name.to_owned())
}

fn wearing(tx: &Tx<'_>, account_id: i64) -> Result<Wearing, Error> {
    let cells: BTreeMap<String, Vec<u16>> = tx
        .armory_cells(account_id)?
        .into_iter()
        .map(|(id, c)| (id, parse_cells(&c)))
        .collect();
    Ok(Wearing {
        slots: tx
            .armory_slots(account_id)?
            .into_iter()
            .map(|(slot, ship, item)| Slot { slot, ship, item })
            .collect(),
        patches: tx
            .armory_patches(account_id)?
            .into_iter()
            .map(|item| Patch {
                cells: cells.get(&item).cloned().unwrap_or_default(),
                item,
            })
            .collect(),
        cells,
    })
}

fn owned_set(tx: &Tx<'_>, account_id: i64, set_id: &str) -> Result<(), Error> {
    if tx
        .armory_sets(account_id)?
        .iter()
        .any(|(id, ..)| id == set_id)
    {
        Ok(())
    } else {
        Err(Error::NoSuchSet)
    }
}

/// Wears a single icon, taking off any worn one that holds one of its cells. Returns those taken off.
fn wear(tx: &Tx<'_>, account_id: i64, item: &str, cells: &[u16]) -> Result<Vec<String>, Error> {
    let w = wearing(tx, account_id)?;
    let mut off = Vec::new();
    for p in &w.patches {
        if p.item != item && p.cells.iter().any(|c| cells.contains(c)) {
            tx.take_off_armory_patch(account_id, &p.item)?;
            off.push(p.item.clone());
        }
    }
    tx.wear_armory_patch(account_id, item)?;
    Ok(off)
}

impl Accounts {
    /// What the account wears.
    pub fn wearing(&self, account_id: i64) -> Result<Wearing, Error> {
        let mut db = self.db();
        let tx = db.tx()?;
        wearing(&tx, account_id)
    }

    /// Puts one of the account's items on a slot (`slot` must be a stock sheet's name, `ship` or
    /// `banner`: the site service checks the name), or empties it with `None`.
    pub fn set_slot(
        &self,
        account_id: i64,
        slot: &str,
        ship: i64,
        item: Option<&str>,
    ) -> Result<Wearing, Error> {
        check_ship(slot, ship)?;
        let mut db = self.db();
        let tx = db.tx()?;
        match item {
            None => {
                tx.clear_armory_slot(account_id, slot, ship)?;
            }
            Some(id) => {
                let row = tx.armory_item(account_id, id)?.ok_or(Error::NoSuchItem)?;
                let goes = slot_of(&row).map_err(bad)?;
                if goes != slot {
                    return Err(bad(format!("{} goes on {goes}, not on {slot}.", row.name)));
                }
                if tx.armory_cells(account_id)?.iter().any(|(i, _)| i == id) {
                    return Err(bad(format!(
                        "{} holds single icons: wear it over the icons sheet instead.",
                        row.name
                    )));
                }
                tx.put_armory_slot(account_id, slot, ship, id)?;
            }
        }
        let out = wearing(&tx, account_id)?;
        tx.commit()?;
        Ok(out)
    }

    /// Makes an item of the icons sheet hold only `cells` (sorted, without repeats), or the whole
    /// sheet again with `None` (or every cell). An item whose cells change is taken off: slots
    /// and worn icons alike.
    pub fn set_armory_cells(
        &self,
        account_id: i64,
        item: &str,
        cells: Option<&[u16]>,
    ) -> Result<Wearing, Error> {
        let mut db = self.db();
        let tx = db.tx()?;
        let row = tx.armory_item(account_id, item)?.ok_or(Error::NoSuchItem)?;
        if row.kind != "graphic" || row.sheet.as_deref() != Some(CELL_SHEET) {
            return Err(bad(
                "Only an item of the HUD icons sheet (icons) holds single icons.",
            ));
        }
        let kept = match cells {
            None => None,
            Some(c) => {
                if c.is_empty() {
                    return Err(bad("Choose at least one icon."));
                }
                if c.iter().any(|&n| n >= CELLS) {
                    return Err(bad(format!(
                        "That isn't one of the sheet's cells: they are 0 to {}.",
                        CELLS - 1
                    )));
                }
                let set: BTreeSet<u16> = c.iter().copied().collect();
                (set.len() < CELLS as usize)
                    .then(|| cells_text(&set.into_iter().collect::<Vec<_>>()))
            }
        };
        tx.take_off_armory_patch(account_id, item)?;
        for (slot, ship, id) in tx.armory_slots(account_id)? {
            if id == item {
                tx.clear_armory_slot(account_id, &slot, ship)?;
            }
        }
        tx.set_armory_cells(item, kept.as_deref())?;
        let out = wearing(&tx, account_id)?;
        tx.commit()?;
        Ok(out)
    }

    /// Wears a single-icon item over the icons sheet in use, taking off any worn one that holds
    /// one of its cells.
    pub fn wear_patch(&self, account_id: i64, item: &str) -> Result<Wearing, Error> {
        let mut db = self.db();
        let tx = db.tx()?;
        let row = tx.armory_item(account_id, item)?.ok_or(Error::NoSuchItem)?;
        let Some((_, cells)) = tx
            .armory_cells(account_id)?
            .into_iter()
            .find(|(i, _)| i == item)
        else {
            return Err(bad(format!(
                "{} is a whole sheet: put it on its slot instead.",
                row.name
            )));
        };
        wear(&tx, account_id, item, &parse_cells(&cells))?;
        let out = wearing(&tx, account_id)?;
        tx.commit()?;
        Ok(out)
    }

    /// Takes a worn single-icon item off: its cells show the sheet underneath again.
    pub fn take_off_patch(&self, account_id: i64, item: &str) -> Result<Wearing, Error> {
        let mut db = self.db();
        let tx = db.tx()?;
        tx.armory_item(account_id, item)?.ok_or(Error::NoSuchItem)?;
        if !tx.take_off_armory_patch(account_id, item)? {
            return Err(bad("You aren't wearing that."));
        }
        let out = wearing(&tx, account_id)?;
        tx.commit()?;
        Ok(out)
    }

    /// The account's sets, oldest first, each with its items in order.
    pub fn armory_sets(&self, account_id: i64) -> Result<Vec<Set>, Error> {
        let mut db = self.db();
        let tx = db.tx()?;
        sets(&tx, account_id)
    }

    /// Makes a new, empty set.
    pub fn new_set(&self, account_id: i64, name: &str) -> Result<Set, Error> {
        let name = set_name(name)?;
        let id = secret::random_text(16)?;
        let now = self.clock.now();
        let mut db = self.db();
        let tx = db.tx()?;
        if tx.armory_sets(account_id)?.len() >= SETS_PER_ACCOUNT {
            return Err(bad(format!(
                "You keep {SETS_PER_ACCOUNT} sets, as many as an account may. Remove one first."
            )));
        }
        tx.insert_armory_set(account_id, &id, &name, now)?;
        tx.commit()?;
        Ok(Set {
            id,
            name,
            created_at: now,
            items: Vec::new(),
        })
    }

    /// Renames one of the account's sets.
    pub fn rename_set(&self, account_id: i64, set_id: &str, name: &str) -> Result<Set, Error> {
        let name = set_name(name)?;
        let mut db = self.db();
        let tx = db.tx()?;
        if !tx.rename_armory_set(account_id, set_id, &name)? {
            return Err(Error::NoSuchSet);
        }
        let out = sets(&tx, account_id)?
            .into_iter()
            .find(|s| s.id == set_id)
            .ok_or(Error::Internal)?;
        tx.commit()?;
        Ok(out)
    }

    /// Removes one of the account's sets. Its items stay in the Armory, in no set.
    pub fn remove_set(&self, account_id: i64, set_id: &str) -> Result<(), Error> {
        let mut db = self.db();
        let tx = db.tx()?;
        if !tx.delete_armory_set(account_id, set_id)? {
            return Err(Error::NoSuchSet);
        }
        tx.commit()
    }

    /// Puts one of the account's items at the end of a set (out of any other), or takes it out
    /// of this one with `put` false.
    pub fn put_in_set(
        &self,
        account_id: i64,
        set_id: &str,
        item: &str,
        put: bool,
    ) -> Result<Set, Error> {
        let mut db = self.db();
        let tx = db.tx()?;
        owned_set(&tx, account_id, set_id)?;
        tx.armory_item(account_id, item)?.ok_or(Error::NoSuchItem)?;
        let here = tx
            .armory_set_items(account_id)?
            .iter()
            .any(|(s, i, _)| s == set_id && i == item);
        if put {
            if !here {
                tx.put_in_armory_set(set_id, item)?;
            }
        } else if !here || !tx.take_out_of_armory_set(item)? {
            return Err(bad("That isn't in this set."));
        }
        let out = sets(&tx, account_id)?
            .into_iter()
            .find(|s| s.id == set_id)
            .ok_or(Error::Internal)?;
        tx.commit()?;
        Ok(out)
    }

    /// Wears a set: plans it (see the module notes), then, unless `preview`, carries out every
    /// step that changes something. `ships` chooses the ship for a ship item of the set (0: leave
    /// it out); a ship item not named goes on the next ship in set order. Two ships on one ship
    /// is refused before anything changes.
    pub fn apply_set(
        &self,
        account_id: i64,
        set_id: &str,
        ships: &BTreeMap<String, i64>,
        preview: bool,
    ) -> Result<Plan, Error> {
        let mut db = self.db();
        let tx = db.tx()?;
        let set = sets(&tx, account_id)?
            .into_iter()
            .find(|s| s.id == set_id)
            .ok_or(Error::NoSuchSet)?;
        let w = wearing(&tx, account_id)?;
        let mut members = Vec::new();
        for id in &set.items {
            members.push(tx.armory_item(account_id, id)?.ok_or(Error::Internal)?);
        }
        let mut plan = plan(&members, ships, &w)?;
        if !preview {
            for s in plan.steps.iter().filter(|s| !s.same) {
                if s.over {
                    wear(&tx, account_id, &s.item, &w.cells[&s.item])?;
                } else {
                    tx.put_armory_slot(account_id, &s.slot, s.ship, &s.item)?;
                }
            }
            tx.commit()?;
            plan.applied = true;
        }
        Ok(plan)
    }
}

fn sets(tx: &Tx<'_>, account_id: i64) -> Result<Vec<Set>, Error> {
    let mut by: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (set, item, _) in tx.armory_set_items(account_id)? {
        by.entry(set).or_default().push(item);
    }
    Ok(tx
        .armory_sets(account_id)?
        .into_iter()
        .map(|(id, name, created_at)| Set {
            items: by.remove(&id).unwrap_or_default(),
            id,
            name,
            created_at,
        })
        .collect())
}

/// What wearing `members` (a set's items, in order) does, given what is worn now (Dare's
/// `armory-sets.plan`): each ship on its chosen ship, each other item on its kind for every ship,
/// the first of a kind winning; single icons last, over the sheet, the first holding a cell winning.
pub fn plan(
    members: &[ArmoryRow],
    ships: &BTreeMap<String, i64>,
    now: &Wearing,
) -> Result<Plan, Error> {
    let worn = |slot: &str, ship: i64| {
        now.slots
            .iter()
            .find(|s| s.slot == slot && s.ship == ship)
            .map(|s| s.item.clone())
    };
    let name_of = |id: &str| {
        members
            .iter()
            .find(|m| m.id == id)
            .map_or_else(|| id.to_owned(), |m| m.name.clone())
    };
    let (mut steps, mut icons, mut skipped) = (Vec::new(), Vec::<Step>::new(), Vec::new());
    let mut kinds: BTreeMap<String, String> = BTreeMap::new();
    let mut taken: BTreeMap<i64, String> = BTreeMap::new();
    let mut next_ship = 0;
    let skip = |m: &ArmoryRow, why: String| Skipped {
        item: m.id.clone(),
        name: m.name.clone(),
        why,
    };
    for m in members {
        let slot = match slot_of(m) {
            Ok(s) => s,
            Err(why) => {
                skipped.push(skip(m, why));
                continue;
            }
        };
        if slot == SHIP_SLOT {
            let ship = match ships.get(&m.id) {
                Some(&n) => n,
                None if next_ship < SHIPS => {
                    next_ship += 1;
                    next_ship
                }
                None => 0,
            };
            if ship == 0 {
                skipped.push(skip(m, "no ship chosen".into()));
                continue;
            }
            check_ship(SHIP_SLOT, ship)?;
            if let Some(other) = taken.get(&ship) {
                return Err(bad(format!(
                    "{} and {} are both on the {}. Pick another ship for one of them.",
                    name_of(other),
                    m.name,
                    SHIP_NAMES[(ship - 1) as usize]
                )));
            }
            taken.insert(ship, m.id.clone());
            let here = worn(SHIP_SLOT, ship);
            let same = here.as_deref() == Some(m.id.as_str());
            steps.push(Step {
                item: m.id.clone(),
                name: m.name.clone(),
                slot,
                ship,
                over: false,
                replaces: here.filter(|_| !same).into_iter().collect(),
                same,
            });
            continue;
        }
        if let Some(cells) = now.cells.get(&m.id) {
            if let Some(clash) = icons
                .iter()
                .find(|o| now.cells[&o.item].iter().any(|c| cells.contains(c)))
            {
                let n = now.cells[&clash.item].len();
                skipped.push(skip(
                    m,
                    format!(
                        "{} is the set's {} there",
                        clash.name,
                        if n == 1 { "icon" } else { "icons" }
                    ),
                ));
                continue;
            }
            let same = now.patches.iter().any(|p| p.item == m.id);
            let replaces = if same {
                Vec::new()
            } else {
                now.patches
                    .iter()
                    .filter(|p| p.cells.iter().any(|c| cells.contains(c)))
                    .map(|p| p.item.clone())
                    .collect()
            };
            icons.push(Step {
                item: m.id.clone(),
                name: m.name.clone(),
                slot,
                ship: 0,
                over: true,
                replaces,
                same,
            });
            continue;
        }
        if let Some(first) = kinds.get(&slot) {
            skipped.push(skip(m, format!("{} is the set's {slot}", name_of(first))));
            continue;
        }
        kinds.insert(slot.clone(), m.id.clone());
        let here = worn(&slot, 0);
        let same = here.as_deref() == Some(m.id.as_str());
        steps.push(Step {
            item: m.id.clone(),
            name: m.name.clone(),
            slot,
            ship: 0,
            over: false,
            replaces: here.filter(|_| !same).into_iter().collect(),
            same,
        });
    }
    steps.extend(icons);
    Ok(Plan {
        steps,
        skipped,
        applied: false,
    })
}
