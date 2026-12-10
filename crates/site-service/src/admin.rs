//! The admin role, and the pages only admins see.
//!
//! Who is an admin is set in one place only: the file `SITE_ADMINS` names, read when the service
//! starts and again on `SIGHUP`. Nothing on the web or in the API grants, revokes or lists
//! admins. Each line of the file is an account id (a line of digits only) or a pilot name; blank
//! lines and lines starting with `#` are skipped.
//!
//! Admin is decided by account id only. A pilot name in the file is a convenience: it is looked
//! up when the file is read, and the id of the account holding it then is what is kept (and
//! logged). It is never looked up again until the file is next read, so signing up a listed name,
//! or taking one after it is released, makes nobody an admin. A listed name that no account holds
//! when the file is read is an error, like any other bad line.
//!
//! Admin pages are files in the folder `SITE_ADMIN_PAGES`, `<page>.html`, read on each request so
//! an edit shows at once. They are served by `GET /api/admin/pages/{page}` to a signed-in admin
//! only: to anyone else, signed in or not, the answer is the same 404 as for any path that
//! does not exist, so a page's existence is not revealed.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use site_accounts::{Account, Accounts, rules};

/// Who the admins are, as the admin file last said.
#[derive(Debug, Default)]
pub struct Admins {
    /// The admin file, or `None` for a site without admins.
    path: Option<PathBuf>,
    list: RwLock<List>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct List {
    /// The admins' account ids: those listed, and those the listed names resolved to.
    ids: BTreeSet<i64>,
    /// Each listed pilot name with the account id it resolved to, for the log.
    names: Vec<(String, i64)>,
}

impl Admins {
    /// A site without admins.
    pub fn none() -> Self {
        Self::default()
    }

    /// Reads the admin file at `path`, resolving its pilot names in `accounts`. A file that
    /// cannot be read, a line that is neither an account id nor a pilot name, or a name no
    /// account holds, is an error.
    pub fn load(path: &Path, accounts: &Accounts) -> Result<Self, String> {
        let list = read(path, accounts)?;
        log(path, &list);
        Ok(Self {
            path: Some(path.to_owned()),
            list: RwLock::new(list),
        })
    }

    /// Reads the admin file again, resolving its names afresh. On an error the list stays as it
    /// was. Returns how many accounts are admins.
    pub fn reload(&self, accounts: &Accounts) -> Result<usize, String> {
        let Some(path) = &self.path else {
            return Ok(0);
        };
        let list = read(path, accounts)?;
        log(path, &list);
        let n = list.ids.len();
        *self.list.write().unwrap_or_else(|e| e.into_inner()) = list;
        Ok(n)
    }

    /// Whether `account` is an admin: by its id only, never by the names it holds now.
    pub fn is_admin(&self, account: &Account) -> bool {
        let list = self.list.read().unwrap_or_else(|e| e.into_inner());
        list.ids.contains(&account.id)
    }
}

fn read(path: &Path, accounts: &Accounts) -> Result<List, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("the admin file {}: {e}", path.display()))?;
    let mut list = List::default();
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.bytes().all(|b| b.is_ascii_digit()) {
            let id = line.parse().map_err(|_| {
                format!(
                    "the admin file {}, line {}: not an account id",
                    path.display(),
                    n + 1
                )
            })?;
            list.ids.insert(id);
        } else {
            let name = rules::pilot_name(line).map_err(|_| {
                format!(
                    "the admin file {}, line {}: neither an account id nor a pilot name",
                    path.display(),
                    n + 1
                )
            })?;
            // A checked pilot name has no `@`, so this looks up names only, never an email.
            let id = accounts
                .account_id_for_login(&name)
                .map_err(|e| format!("the admin file {}: looking up names: {e}", path.display()))?
                .ok_or_else(|| {
                    format!(
                        "the admin file {}, line {}: no account holds the pilot name {name:?}",
                        path.display(),
                        n + 1
                    )
                })?;
            list.ids.insert(id);
            list.names.push((name, id));
        }
    }
    Ok(list)
}

fn log(path: &Path, list: &List) {
    tracing::info!(
        target: "admin",
        file = %path.display(),
        ids = ?list.ids,
        names = ?list.names,
        "admins loaded (names resolved to these account ids until the file is next read)"
    );
}

/// An admin page's file in `dir`, if `page` is a page name (1–64 of `a`–`z`, `0`–`9` and `-`)
/// and the file is there.
pub fn page(dir: &Path, page: &str) -> Option<String> {
    let ok = (1..=64).contains(&page.len())
        && page
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if !ok {
        return None;
    }
    std::fs::read_to_string(dir.join(format!("{page}.html"))).ok()
}
