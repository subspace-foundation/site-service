//! `site-service names <name>...`: which pilot names a confirmed account holds, for tools on the
//! same server that hand out rights by name (a zone's staff list on the central biller). It says
//! nothing about who holds a name.

use std::path::Path;

use site_accounts::rules;
use site_accounts::store::Store;

/// One line per name, in the order given: `taken <name>` when a confirmed account holds it (it
/// logs in with that name on the central biller), else `free <name>`. A name held by an account
/// that has not confirmed its address is `free`: it cannot log in, and housekeeping removes the
/// account if it never does.
///
/// The database is opened read-only and never made or migrated: a wrong path is an error, not
/// an empty site where every name is free. Control characters in a name are shown escaped
/// (`\u{1b}`), so a name cannot write to the terminal or start a new line of output.
pub fn report(path: &Path, names: &[String]) -> Result<String, String> {
    let mut store = Store::open_read_only(path)?;
    let tx = store
        .tx()
        .map_err(|e| format!("reading the database: {e}"))?;
    let mut out = String::new();
    for name in names {
        let held = tx
            .account_by_name_key(&rules::name_key(name.trim()))
            .map_err(|e| format!("reading the database: {e}"))?
            .is_some_and(|a| a.email_verified_at.is_some());
        out.push_str(if held { "taken " } else { "free " });
        for c in name.chars() {
            if c.is_control() {
                out.extend(c.escape_unicode());
            } else {
                out.push(c);
            }
        }
        out.push('\n');
    }
    Ok(out)
}
