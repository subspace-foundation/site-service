//! Password hashes and single-use tokens.
//!
//! # Passwords
//!
//! Argon2id in PHC string format, with OWASP's minimum configuration (19 MiB, two passes, one
//! lane). These are the same algorithm, parameters and format oss-server's biller writes, so the
//! central biller can check a game login against the very hash stored here (see
//! `docs/design/central-biller.md`). Each hash records its own parameters, so raising them later
//! needs no migration: an older hash still verifies and is replaced at the next sign-in.
//!
//! # Tokens
//!
//! Session cookies, email-verification links and password-reset links carry 256 random bits,
//! base64url without padding. Only the token's SHA-256 is stored, so a copy of the database
//! cannot be used to sign in or to reset a password.

use argon2::{Algorithm, Argon2, Params, PasswordHash, PasswordHasher, PasswordVerifier, Version};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest, Sha256};

use crate::error::Error;

/// Argon2id memory cost in KiB (19 MiB).
const ARGON2_M_KIB: u32 = 19 * 1024;
/// Argon2id passes.
const ARGON2_T: u32 = 2;
/// Argon2id lanes.
const ARGON2_P: u32 = 1;

fn argon2() -> Argon2<'static> {
    // The constants are valid parameters; a failure here is a programming error caught by tests.
    let params = Params::new(ARGON2_M_KIB, ARGON2_T, ARGON2_P, None).expect("argon2 parameters");
    Argon2::new(Algorithm::Argon2id, Version::V0x13, params)
}

/// Fills `buf` from the operating system's random source.
fn random(buf: &mut [u8]) -> Result<(), Error> {
    getrandom::fill(buf).map_err(|e| {
        tracing::error!(target: "accounts", "random source: {e}");
        Error::Internal
    })
}

/// A new Argon2id hash of `password`, as a PHC string.
pub fn hash_password(password: &str) -> Result<String, Error> {
    let mut salt = [0u8; 16];
    random(&mut salt)?;
    argon2()
        .hash_password_with_salt(password.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|e| {
            tracing::error!(target: "accounts", "hashing a password: {e}");
            Error::Internal
        })
}

/// The outcome of checking a password.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    /// Wrong password (or an unreadable hash, which is logged).
    Wrong,
    /// Right password. `rehash` is true when the stored hash uses older parameters and should be
    /// replaced.
    Right {
        /// The stored hash should be replaced with one made with the current parameters.
        rehash: bool,
    },
}

/// Checks `password` against a stored PHC string, with the parameters stored in it.
pub fn check_password(stored: &str, password: &str) -> Check {
    let Ok(h) = PasswordHash::new(stored) else {
        tracing::warn!(target: "accounts", "a stored password hash could not be read");
        return Check::Wrong;
    };
    match argon2().verify_password(password.as_bytes(), &h) {
        Ok(()) => Check::Right {
            rehash: !is_current(&h),
        },
        Err(_) => Check::Wrong,
    }
}

/// True if `h` was made with the current algorithm, version and parameters.
fn is_current(h: &PasswordHash) -> bool {
    h.algorithm.as_str() == argon2::ARGON2ID_IDENT.as_str()
        && h.version == Some(Version::V0x13.into())
        && Params::try_from(h).is_ok_and(|p| {
            p.m_cost() == ARGON2_M_KIB && p.t_cost() == ARGON2_T && p.p_cost() == ARGON2_P
        })
}

/// Spends about as long as checking a real password, for a name with no account, so the time a
/// sign-in takes does not tell whether the name exists.
pub fn check_nothing(password: &str) {
    static DUMMY: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    if let Some(stored) = DUMMY.get_or_init(|| hash_password("not a real password").ok()) {
        let _ = check_password(stored, password);
    }
}

/// A new single-use token: the text to hand out, and the hash to store.
pub fn new_token() -> Result<(String, [u8; 32]), Error> {
    let mut raw = [0u8; 32];
    random(&mut raw)?;
    let text = URL_SAFE_NO_PAD.encode(raw);
    let hash = token_hash(&text);
    Ok((text, hash))
}

/// A new game pass: 16 random bytes, base64url without padding (22 characters, so it fits the
/// login packet's 31-character password field), and the hash to store.
pub fn new_game_pass() -> Result<(String, [u8; 32]), Error> {
    let mut raw = [0u8; 16];
    random(&mut raw)?;
    let text = URL_SAFE_NO_PAD.encode(raw);
    let hash = token_hash(&text);
    Ok((text, hash))
}

/// A new random secret of `len` base64url characters (6 random bits each), for passwords a
/// program makes and a person copies once, such as a zone's biller password.
pub fn random_text(len: usize) -> Result<String, Error> {
    let mut raw = vec![0u8; len.div_ceil(4) * 3];
    random(&mut raw)?;
    let mut text = URL_SAFE_NO_PAD.encode(raw);
    text.truncate(len);
    Ok(text)
}

/// The stored form of a token.
pub fn token_hash(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_password_checks_against_its_own_hash_only() {
        let h = hash_password("correct horse").expect("hash");
        assert!(h.starts_with("$argon2id$v=19$m=19456,t=2,p=1$"), "{h}");
        assert_eq!(
            check_password(&h, "correct horse"),
            Check::Right { rehash: false }
        );
        assert_eq!(check_password(&h, "Correct horse"), Check::Wrong);
        assert_eq!(check_password("not a hash", "correct horse"), Check::Wrong);
    }

    #[test]
    fn a_hash_with_older_parameters_still_checks_and_asks_for_a_rehash() {
        let weak = Argon2::new(
            Algorithm::Argon2id,
            Version::V0x13,
            Params::new(1024, 1, 1, None).expect("params"),
        )
        .hash_password_with_salt(b"correct horse", &[7u8; 16])
        .expect("hash")
        .to_string();
        assert_eq!(
            check_password(&weak, "correct horse"),
            Check::Right { rehash: true }
        );
    }

    #[test]
    fn tokens_are_long_random_and_stored_hashed() {
        let (a, ha) = new_token().expect("token");
        let (b, _) = new_token().expect("token");
        assert_ne!(a, b);
        assert_eq!(a.len(), 43);
        assert_eq!(token_hash(&a), ha);
        assert_ne!(&ha[..], a.as_bytes());
        let (p, hp) = new_game_pass().expect("pass");
        assert_eq!(p.len(), 22);
        assert_eq!(token_hash(&p), hp);
        let z = random_text(31).expect("text");
        assert_eq!(z.len(), 31);
        assert!(
            z.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        );
    }
}
