//! What a pilot name, an email address and a password may be.
//!
//! The limits come from the game, because a Foundation account is also a game login (see
//! `docs/design/central-biller.md`): every pilot name and password accepted here must be one a
//! classic client can type and a zone can carry.
//!
//! - **Pilot names** are 3 to [`NAME_MAX`] characters. ASSS-derived zones cut every login name to
//!   19 characters, so a longer name would reach some zones as a different name.
//! - **Passwords** are 8 to [`PASSWORD_MAX`] printable ASCII characters. The login packet's
//!   password field is 32 bytes including its terminator, and classic clients send ASCII.
//!
//! Names are unique without regard to case: "Nova" and "nova" are the same pilot. The key used for
//! that comparison is [`name_key`].

use crate::error::Error;

/// Shortest pilot name, in characters.
pub const NAME_MIN: usize = 3;
/// Longest pilot name, in characters (what ASSS-derived zones keep of a login name).
pub const NAME_MAX: usize = 19;
/// Shortest password, in characters.
pub const PASSWORD_MIN: usize = 8;
/// Longest password, in characters (the login packet's 32-byte field, less its terminator).
pub const PASSWORD_MAX: usize = 31;
/// Longest email address (RFC 5321's path limit).
pub const EMAIL_MAX: usize = 254;

/// Punctuation a pilot name may hold besides letters, digits and single spaces. Characters with a
/// meaning in game chat (`:` private messages, `;` channels, `,` lists, `?` and `*` commands,
/// `%` and `@`) are left out, so a name can always be typed after a command.
const NAME_PUNCTUATION: &str = "-_.[]()~^'";

/// Names nobody may take, compared on letters and digits only ("Sys Op" is "sysop").
const RESERVED: &[&str] = &[
    "admin",
    "administrator",
    "biller",
    "foundation",
    "guest",
    "moderator",
    "mod",
    "owner",
    "server",
    "staff",
    "subspace",
    "subspacefoundation",
    "support",
    "sysop",
    "system",
    "zone",
];

/// Why a name in the guests' form ([`crate::guest_names`]) is refused.
pub const GUEST_FORM: &str =
    "Names like that are kept for guests. Pick another, or add a word or a character.";

/// Checks a pilot name and returns it as it will be stored (unchanged: no trimming or case
/// folding, so a pilot is shown exactly as they chose).
pub fn pilot_name(input: &str) -> Result<String, Error> {
    let bad = |why: &str| Err(Error::InvalidName(why.to_owned()));
    let len = input.chars().count();
    if !(NAME_MIN..=NAME_MAX).contains(&len) {
        return bad(&format!(
            "A pilot name is {NAME_MIN} to {NAME_MAX} characters."
        ));
    }
    if !input
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphanumeric())
    {
        return bad("A pilot name starts with a letter or a digit.");
    }
    if input.ends_with(' ') {
        return bad("A pilot name does not end with a space.");
    }
    if input.contains("  ") {
        return bad("A pilot name has at most one space in a row.");
    }
    if let Some(c) = input
        .chars()
        .find(|&c| !(c.is_ascii_alphanumeric() || c == ' ' || NAME_PUNCTUATION.contains(c)))
    {
        return bad(&format!(
            "A pilot name may hold letters, digits, single spaces and {NAME_PUNCTUATION}; \
             '{}' is not allowed.",
            c.escape_default()
        ));
    }
    let bare: String = input
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if RESERVED.contains(&bare.as_str()) {
        return bad("That pilot name is reserved.");
    }
    // Last, so that a guest name passes every other rule: zones can carry it like any name.
    if crate::guest_names::is_guest_name(input) {
        return bad(GUEST_FORM);
    }
    Ok(input.to_owned())
}

/// The key two pilot names are compared by: the name in lower case. Names are ASCII (see
/// [`pilot_name`]), so this is exact.
pub fn name_key(name: &str) -> String {
    name.to_ascii_lowercase()
}

/// The key "forgot password" looks a pilot name up by, and rate-limits it by: the trimmed name
/// in lower case. Only the length is checked, so the answer says nothing about which names exist.
pub fn forgot_login_key(input: &str) -> Result<String, Error> {
    let name = input.trim();
    if !(NAME_MIN..=NAME_MAX).contains(&name.chars().count()) {
        return Err(Error::InvalidName(format!(
            "A pilot name is {NAME_MIN} to {NAME_MAX} characters."
        )));
    }
    Ok(name_key(name))
}

/// Characters an email address's local part may hold besides ASCII letters and digits: RFC 5322's
/// `atext`, which leaves out everything with a meaning in a header (`, ; < > ( ) " \ [ ] :`
/// and `@`). Quoted local parts are not accepted.
pub const LOCAL_PUNCTUATION: &str = "!#$%&'*+-/=?^_`{|}~.";

/// Checks an email address and returns it trimmed.
///
/// The address goes into a `To:` header that `sendmail -t` reads, so it must be exactly one plain
/// address: a local part of ASCII letters, digits and [`LOCAL_PUNCTUATION`] (no leading, trailing
/// or doubled dot), one `@`, and a domain of dotted labels made of ASCII letters, digits and
/// inner hyphens (an international domain is entered in its `xn--` form, as browsers send it).
/// Beyond that the check is loose: the confirmation email is the real test.
pub fn email(input: &str) -> Result<String, Error> {
    let bad = || Err(Error::InvalidEmail);
    let e = input.trim();
    if e.len() < 3 || e.len() > EMAIL_MAX {
        return bad();
    }
    let Some((local, domain)) = e.split_once('@') else {
        return bad();
    };
    if local.is_empty() || local.len() > 64 {
        return bad();
    }
    if !local
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || LOCAL_PUNCTUATION.contains(c))
    {
        return bad();
    }
    if local.starts_with('.') || local.ends_with('.') || local.contains("..") {
        return bad();
    }
    let labels: Vec<&str> = domain.split('.').collect();
    if labels.len() < 2 {
        return bad();
    }
    for label in labels {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        {
            return bad();
        }
    }
    Ok(e.to_owned())
}

/// The key two email addresses are compared by: the whole address in lower case. One account per
/// address.
pub fn email_key(email: &str) -> String {
    email.to_lowercase()
}

/// Checks a password against the rules. `names` are the account's pilot names; the password may
/// not be one of them.
pub fn password(input: &str, names: &[&str]) -> Result<(), Error> {
    let bad = |why: &str| Err(Error::InvalidPassword(why.to_owned()));
    if input.chars().any(|c| !(' '..='~').contains(&c)) {
        return bad(
            "A password uses printable ASCII characters only (letters, digits, spaces and \
             punctuation), so it can be typed in every game client.",
        );
    }
    let len = input.len();
    if !(PASSWORD_MIN..=PASSWORD_MAX).contains(&len) {
        return bad(&format!(
            "A password is {PASSWORD_MIN} to {PASSWORD_MAX} characters."
        ));
    }
    if input.trim() != input {
        return bad("A password does not start or end with a space.");
    }
    if names.iter().any(|n| n.eq_ignore_ascii_case(input)) {
        return bad("A password is not the same as a pilot name.");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_within_the_rules_are_kept_as_typed() {
        for n in [
            "Nova",
            "a-1",
            "Red Five",
            "x_y.z",
            "Ace[X]",
            "ninebytes19charsxyz",
        ] {
            assert_eq!(pilot_name(n).as_deref(), Ok(n), "{n}");
        }
    }

    #[test]
    fn names_outside_the_rules_are_refused() {
        for n in [
            "ab",                   // too short
            "twentycharacterslong", // 20 > 19
            " Nova",                // leading space
            "-Nova",                // leading punctuation
            "Nova ",                // trailing space
            "No  va",               // double space
            "No:va",                // chat syntax
            "Növa",                 // not ASCII
            "Sys Op",               // reserved, once bare
            "ADMIN",                // reserved, any case
        ] {
            assert!(matches!(pilot_name(n), Err(Error::InvalidName(_))), "{n}");
        }
    }

    #[test]
    fn name_keys_ignore_case() {
        assert_eq!(name_key("Red Five"), name_key("rED fIVE"));
    }

    #[test]
    fn emails_are_trimmed_and_loosely_checked() {
        assert_eq!(
            email("  pilot@example.org ").as_deref(),
            Ok("pilot@example.org")
        );
        for e in [
            "",
            "a",
            "no-at.example.org",
            "@example.org",
            "a@b",
            "a@.org",
            "a@b..org",
            "a b@example.org",
            "a@b@example.org",
            "a@example.org.",
            ".a@example.org",
            "a.@example.org",
            "a..b@example.org",
            "a@-b.org",
            "a@b-.org",
            "a@b_c.org",
            "pilot@exämple.org",
            "pïlot@example.org",
        ] {
            assert_eq!(email(e), Err(Error::InvalidEmail), "{e}");
        }
        for e in [
            "o'brien+site@mail.example.org",
            "first.last@example.org",
            "x_y-z@sub-domain.example.org",
            "a@xn--exmple-cua.org",
        ] {
            assert_eq!(email(e).as_deref(), Ok(e), "{e}");
        }
        assert_eq!(email_key("Pilot@Example.ORG"), "pilot@example.org");
    }

    #[test]
    fn an_email_address_is_one_recipient_and_nothing_else() {
        // Each of these would reach sendmail -t as more than one recipient, a display name, a
        // comment or a header; none is a plain address.
        for e in [
            "a,b@example.org",
            "a@example.org,b@example.org",
            "a@x,y.org",
            "a;b@example.org",
            "a<b>@example.org",
            "<a@example.org>",
            "a(c)@example.org",
            "\"a b\"@example.org",
            "a\\b@example.org",
            "a:b@example.org",
            "a[b]@example.org",
            "a@example.org\r\nBcc: c@example.org",
            "a@exa\u{0}mple.org",
        ] {
            assert_eq!(email(e), Err(Error::InvalidEmail), "{e:?}");
        }
    }

    #[test]
    fn passwords_fit_the_login_packet() {
        assert!(password("correct horse", &["Nova"]).is_ok());
        assert!(password(&"x".repeat(31), &[]).is_ok());
        for p in [
            "short",
            &"x".repeat(32),
            " padded pass",
            "pässwörd123",
            "tab\tinside",
        ] {
            assert!(
                matches!(password(p, &[]), Err(Error::InvalidPassword(_))),
                "{p}"
            );
        }
        assert!(matches!(
            password("red five!", &["Red Five!"]),
            Err(Error::InvalidPassword(_))
        ));
    }
}
