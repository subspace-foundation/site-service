//! The admin role, and the pages only admins see.
//!
//! Who is an admin is set in one place only: the file `SITE_ADMINS` names, read when the service
//! starts and again on `SIGHUP`. Nothing on the web or in the API grants, revokes or lists
//! admins. Each line of the file is an account id or a pilot name; blank lines and lines starting
//! with `#` are skipped. An account is an admin while its id is listed or it holds a listed name.
//!
//! Admin pages are files in the folder `SITE_ADMIN_PAGES`, `<page>.html`, read on each request so
//! an edit shows at once. They are served by `GET /api/admin/pages/{page}` to a signed-in admin
//! only: to anyone else, signed in or not, the answer is the same 404 as for any path that
//! does not exist, so a page's existence is not revealed.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use site_accounts::{Account, rules};

/// Who the admins are, as the admin file last said.
#[derive(Debug, Default)]
pub struct Admins {
    /// The admin file, or `None` for a site without admins.
    path: Option<PathBuf>,
    list: RwLock<List>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct List {
    ids: BTreeSet<i64>,
    /// Pilot names, as [`rules::name_key`] gives them.
    names: BTreeSet<String>,
}

impl Admins {
    /// A site without admins.
    pub fn none() -> Self {
        Self::default()
    }

    /// Reads the admin file at `path`. A file that cannot be read, or has a line that is neither
    /// an account id nor a pilot name, is an error.
    pub fn load(path: &Path) -> Result<Self, String> {
        let list = read(path)?;
        log(path, &list);
        Ok(Self {
            path: Some(path.to_owned()),
            list: RwLock::new(list),
        })
    }

    /// Reads the admin file again. On an error the list stays as it was. Returns how many
    /// entries the file has.
    pub fn reload(&self) -> Result<usize, String> {
        let Some(path) = &self.path else {
            return Ok(0);
        };
        let list = read(path)?;
        log(path, &list);
        let n = list.ids.len() + list.names.len();
        *self.list.write().unwrap_or_else(|e| e.into_inner()) = list;
        Ok(n)
    }

    /// Whether `account` is an admin now.
    pub fn is_admin(&self, account: &Account) -> bool {
        let list = self.list.read().unwrap_or_else(|e| e.into_inner());
        list.ids.contains(&account.id)
            || account
                .names
                .iter()
                .any(|n| list.names.contains(&rules::name_key(&n.name)))
    }
}

fn read(path: &Path) -> Result<List, String> {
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
            list.names.insert(rules::name_key(&name));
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
        "admins loaded"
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
