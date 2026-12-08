# Foundation accounts

## The model

A Foundation account is a person: **one email address, one password, one to five pilot names**.
Any pilot name with the account's password is a sign-in to the site, and later a game login on
zones that use the central biller (`central-biller.md`). So the rules are the game's:

| | Rule | Why |
|---|---|---|
| Pilot name | 3 to 19 characters: ASCII letters, digits, single spaces and `- _ . [ ] ( ) ~ ^ '`; starts with a letter or digit; no trailing space | ASSS-derived zones cut a login name to 19 characters; chat syntax uses `: ; , ? * % @` |
| Name uniqueness | Without regard to case, across all accounts | "Nova" and "nova" are one pilot in game |
| Reserved names | `admin`, `sysop`, `staff`, `system` and a few more, compared on letters and digits only | Nobody can pass as staff |
| Guest names | An adjective and a noun from the guest lists ("Wobbly Comet"), or a guest noun and a number from 100 to 999 ("Comet 417"), in any case, are refused | They are kept for guests on the central biller |
| Password | 8 to 31 printable ASCII characters, no space at either end, not one of the account's names | The login packet's password field is 32 bytes with its terminator; classic clients send ASCII |
| Email | One account per address, compared without regard to case | Recovery goes to one person |
| Email form | One plain address: a local part of ASCII letters, digits and RFC 5322 `atext` punctuation (never `, ; < > ( ) " \ [ ] :`), one `@`, a domain of ASCII letter-digit-hyphen labels (`xn--` for international names) | The address goes into a `To:` header that `sendmail -t` reads, so it can never name a second recipient |

## Flows

- **Sign up** reserves the name at once and emails a confirmation link (48 hours). The account
  cannot sign in until the address is confirmed. An account never confirmed is removed after
  7 days, which frees its name, so nobody can hold names with addresses they do not own.
- **Sign up without an address**: the account is active and signed in at once, and has no
  password recovery: nobody can reset its password. "Forgot password" for it answers as for any
  name and sends nothing. It can add an address later (signed in, with its password): a link
  goes to the address, and following it puts the address on the account. Until then the account keeps working as it
  is; if the address goes to another account first, the link fails and nothing changes.
- **Confirm**: following the link confirms the address and signs in.
- **Sign in** with any pilot name, or the email address, and the password.
- **Forgot password**: give a pilot name (or the email address); a link (60 minutes) goes to
  the account's address. A new password ends every session and every other
  reset link, confirms the address (the link proved it), and signs in.
- **Change password** (signed in, with the current one) ends every other session.
- **Pilot names**: add up to five once confirmed; release any but the last. A released name is
  held for 30 days, during which only its old account can take it back, so nobody can pick it up
  at once and pass as its old holder.

## Security decisions

- **No address enumeration.** Sign-up, "resend the link" and "forgot password" answer the same
  whether or not the address (or, for "forgot password", the pilot name) has an account. Signing up with a registered address makes nothing
  and emails its owner instead. Pilot names are public anyway, so "name taken" is said plainly.
  Sign-in says "the name or password is not right" for both, and spends a password check's time
  on unknown names too; "confirm your email first" is said only after the right password.
- **Passwords**: Argon2id, 19 MiB, two passes, one lane (OWASP's minimum), PHC strings. Hashes
  with older parameters still verify and are replaced at the next sign-in, never over a password
  changed in between. Hashing runs outside the database lock.
- **Tokens** (sessions, links): 256 random bits from the operating system; only their SHA-256 is
  stored, so a copy of the database signs nobody in. Links are single use, expire, and work only
  while the account still has the address they were sent to. Tokens travel after `#` in links,
  so they never reach logs.
- **Cookies**: `__Host-` prefix, `Secure`, `HttpOnly`, `SameSite=Lax`.
- **Cross-site writes** are refused by an `Origin` check on every `POST` and `DELETE`, on top of
  `SameSite` and JSON-only bodies.
- **Rate limits** on every action that sends email, checks a password or tries a token, per client
  address and per target (`docs/api.md`). Failed sign-ins count per account (all of its logins
  together) and client address; successes do not, so a pilot cannot be locked out by someone
  failing on purpose from elsewhere.
- **Mail never holds up an answer.** Emails go to a queue that a background thread delivers, so
  "resend the link" and "forgot password" take the same time whether or not the address has an
  account.
- **Email** goes through the host's `sendmail`, so the mail provider's credentials live in the
  mail relay's configuration, not in this service. Header values are checked for line breaks.
- **Storage**: SQLite in WAL mode, foreign keys on, schema versioned with `user_version`; a newer
  database is refused rather than misread.

## Not in this slice

- changing the email address (a confirmation to the new address, a notice to the old one);
- deleting an account and exporting its data;
- attaching GitHub or Discord sign-in for pack authors;
- the account pages themselves (the Hub's design system), the central biller and the zone link
  (designed in this folder).
