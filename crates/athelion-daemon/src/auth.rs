//! Password hashing and session tokens.

use argon2::password_hash::SaltString;
use argon2::{Argon2, PasswordHash, PasswordHasher, PasswordVerifier};
use sha2::{Digest, Sha256};

pub const MIN_PASSWORD_LENGTH: usize = 12;
/// How long a login lasts: it ends after `idle` seconds without use,
/// and `max` seconds after it began whatever its use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionLife {
    /// Seconds a session may go unused.
    pub idle: u64,
    /// Seconds after which a session ends in any case.
    pub max: u64,
}

/// A login as it is unless asked otherwise: an hour without use, a day
/// in all (the figures NIST SP 800-63B gives for a login by password
/// alone that guards more than trifles). An open web UI counts as use.
pub const SESSION: SessionLife = SessionLife { idle: 3600, max: 24 * 3600 };
/// A login with "keep me signed in": thirty days without use, ninety in all.
pub const REMEMBERED_SESSION: SessionLife = SessionLife { idle: 30 * 24 * 3600, max: 90 * 24 * 3600 };
/// A session's end is not moved for less than this many seconds, so that
/// use does not mean a write to the database with every request.
pub const SESSION_RENEW_STEP: u64 = 300;

/// Whether `text` is a password hash as `hash_password` makes them: the
/// local administration channel takes nothing else.
pub fn is_password_hash(text: &str) -> bool {
    PasswordHash::new(text).is_ok_and(|hash| hash.algorithm == argon2::ARGON2ID_IDENT && hash.hash.is_some() && hash.salt.is_some())
}

/// Hashes a password with Argon2id and a random salt (PHC string format).
pub fn hash_password(password: &str) -> String {
    let salt = SaltString::encode_b64(&rand::random::<[u8; 16]>()).expect("16 bytes is a valid salt length");
    Argon2::default().hash_password(password.as_bytes(), &salt).expect("hashing with default parameters cannot fail").to_string()
}

pub fn verify_password(password: &str, hash: &str) -> bool {
    PasswordHash::new(hash).is_ok_and(|parsed| Argon2::default().verify_password(password.as_bytes(), &parsed).is_ok())
}

/// A fresh session token: 256 random bits, hex-encoded.
pub fn new_token() -> String {
    hex(&rand::random::<[u8; 32]>())
}

/// Only this digest of a token is stored, so that a leaked database does not
/// reveal usable session tokens.
pub fn token_digest(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

/// Marks API tokens, so that one found in a file or log is recognisable.
pub const API_TOKEN_PREFIX: &str = "ath_";

/// A fresh API token for scripts: 256 random bits behind a fixed prefix.
pub fn new_api_token() -> String {
    format!("{API_TOKEN_PREFIX}{}", new_token())
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn unhex<const N: usize>(text: &str) -> Option<[u8; N]> {
    if text.len() != N * 2 || !text.is_ascii() {
        return None;
    }
    let mut out = [0u8; N];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_only_the_right_password() {
        let hash = hash_password("correct horse battery");
        assert!(hash.starts_with("$argon2id$"));
        assert!(verify_password("correct horse battery", &hash));
        assert!(!verify_password("correct horse batterz", &hash));
        assert!(!verify_password("anything", "not a hash"));
        assert_ne!(hash, hash_password("correct horse battery"), "salts differ");
    }

    #[test]
    fn hex_round_trips() {
        assert_eq!(unhex::<3>("00ff1a"), Some([0, 255, 26]));
        assert_eq!(hex(&[0, 255, 26]), "00ff1a");
        assert_eq!(unhex::<3>("00ff1"), None);
        assert_eq!(unhex::<2>("zz00"), None);
        assert_eq!(new_token().len(), 64);
    }
}
