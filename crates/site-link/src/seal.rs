//! Zone secrets at rest: sealed with the service's link key (XChaCha20-Poly1305), bound to their
//! zone id, so a copy of the database alone cannot act as a zone.

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};

/// The key zone secrets are sealed with (`SITE_LINK_KEY`: 64 hex digits).
#[derive(Clone)]
pub struct LinkKey([u8; 32]);

impl std::fmt::Debug for LinkKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LinkKey(..)")
    }
}

impl LinkKey {
    /// The key from 64 hex digits (32 random bytes, for example `openssl rand -hex 32`).
    pub fn from_hex(s: &str) -> Result<Self, String> {
        crate::proto::unhex32(&s.trim().to_ascii_lowercase())
            .map(Self)
            .ok_or_else(|| "the link key must be 64 hex digits (32 random bytes)".to_owned())
    }

    /// A key from raw bytes (tests).
    pub fn from_bytes(b: [u8; 32]) -> Self {
        Self(b)
    }

    fn cipher(&self) -> XChaCha20Poly1305 {
        XChaCha20Poly1305::new((&self.0).into())
    }

    /// Seals `secret` for `zone_id`: 24 bytes of nonce, then the ciphertext and tag.
    pub(crate) fn seal(&self, zone_id: &str, secret: &[u8; 32]) -> Option<Vec<u8>> {
        let mut nonce = [0u8; 24];
        getrandom::fill(&mut nonce).ok()?;
        let ct = self
            .cipher()
            .encrypt(
                &XNonce::try_from(&nonce[..]).ok()?,
                Payload {
                    msg: secret,
                    aad: zone_id.as_bytes(),
                },
            )
            .ok()?;
        let mut out = nonce.to_vec();
        out.extend_from_slice(&ct);
        Some(out)
    }

    /// Opens what [`seal`](Self::seal) made for `zone_id`; `None` if it was made with another key
    /// or for another zone, or was changed.
    pub(crate) fn open(&self, zone_id: &str, sealed: &[u8]) -> Option<[u8; 32]> {
        if sealed.len() < 24 {
            return None;
        }
        let (nonce, ct) = sealed.split_at(24);
        let pt = self
            .cipher()
            .decrypt(
                &XNonce::try_from(nonce).ok()?,
                Payload {
                    msg: ct,
                    aad: zone_id.as_bytes(),
                },
            )
            .ok()?;
        pt.try_into().ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sealed_secret_opens_only_with_its_key_and_zone() {
        let k = LinkKey::from_bytes([7; 32]);
        let s = k.seal("z1", &[9; 32]).expect("seal");
        assert_eq!(s.len(), 24 + 32 + 16);
        assert_eq!(k.open("z1", &s), Some([9; 32]));
        assert_eq!(k.open("z2", &s), None);
        assert_eq!(LinkKey::from_bytes([8; 32]).open("z1", &s), None);
        let mut bad = s.clone();
        bad[30] ^= 1;
        assert_eq!(k.open("z1", &bad), None);
        assert!(LinkKey::from_hex(&"ab".repeat(32)).is_ok());
        assert!(LinkKey::from_hex("abc").is_err());
    }
}
