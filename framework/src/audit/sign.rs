//! Signed checkpoints: an Ed25519 key, kept outside the database
//! (`AUDIT_SIGNING_KEY`), signs the chain's head from time to time. A
//! rewritten chain no longer matches its signed checkpoints unless whoever
//! rewrote it also holds the key.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair as _, UnparsedPublicKey};

use super::chain::sha256_hex;

/// The key checkpoints are signed with.
pub struct SigningKey {
    pair: Ed25519KeyPair,
    public: String,
}

impl std::fmt::Debug for SigningKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SigningKey")
            .field("public", &self.public)
            .finish_non_exhaustive()
    }
}

impl SigningKey {
    /// From `AUDIT_SIGNING_KEY`: the base64 of a 32-byte Ed25519 seed.
    ///
    /// # Errors
    ///
    /// When it isn't base64 of 32 bytes.
    pub fn from_base64(seed: &str) -> Result<Self, String> {
        let bytes = STANDARD
            .decode(seed.trim())
            .map_err(|_| "AUDIT_SIGNING_KEY is not base64".to_string())?;
        if bytes.len() != 32 {
            return Err(format!(
                "AUDIT_SIGNING_KEY must be 32 bytes (base64 of an Ed25519 seed), got {}",
                bytes.len()
            ));
        }
        let pair = Ed25519KeyPair::from_seed_unchecked(&bytes)
            .map_err(|_| "AUDIT_SIGNING_KEY is not a valid Ed25519 seed".to_string())?;
        let public = STANDARD.encode(pair.public_key().as_ref());
        Ok(Self { pair, public })
    }

    /// A new random key and its seed as base64 (`./app audit-keygen`).
    ///
    /// # Panics
    ///
    /// Never: any 32 bytes are a seed.
    #[must_use]
    pub fn generate() -> (Self, String) {
        let mut seed = [0u8; 32];
        rand::Rng::fill(&mut rand::rng(), &mut seed);
        let encoded = STANDARD.encode(seed);
        let key = Self::from_base64(&encoded).expect("32 random bytes are a seed");
        (key, encoded)
    }

    /// The public key, base64 — what verifies the signatures.
    #[must_use]
    pub fn public_key(&self) -> &str {
        &self.public
    }

    /// A short fingerprint of the public key, for showing and comparing.
    #[must_use]
    pub fn fingerprint(&self) -> String {
        fingerprint(&self.public)
    }

    /// The signature of `message`, base64.
    #[must_use]
    pub fn sign(&self, message: &[u8]) -> String {
        STANDARD.encode(self.pair.sign(message).as_ref())
    }
}

/// The first 16 hex digits of the SHA-256 of a base64 public key.
#[must_use]
pub fn fingerprint(public_b64: &str) -> String {
    sha256_hex(public_b64.as_bytes())[..16].to_string()
}

/// Whether `signature` (base64) is `public` (base64)'s signature of
/// `message`.
#[must_use]
pub fn verify(public: &str, message: &[u8], signature: &str) -> bool {
    let (Ok(public), Ok(signature)) = (STANDARD.decode(public), STANDARD.decode(signature)) else {
        return false;
    };
    UnparsedPublicKey::new(&ED25519, public)
        .verify(message, &signature)
        .is_ok()
}

/// What a checkpoint signs: the chain (its genesis hash), the head entry
/// and the checkpoint's time.
#[must_use]
pub fn checkpoint_message(chain: &str, seq: i64, hash: &str, at: &str) -> Vec<u8> {
    format!("fse-audit-checkpoint:v1\n{chain}\n{seq}\n{hash}\n{at}").into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_signature_checks_out_only_with_its_key_and_message() {
        let (key, seed) = SigningKey::generate();
        let again = SigningKey::from_base64(&seed).unwrap();
        assert_eq!(key.public_key(), again.public_key());
        let message = checkpoint_message("chain", 7, "abc", "2026-01-01T00:00:00.000Z");
        let signature = key.sign(&message);
        assert!(verify(key.public_key(), &message, &signature));
        let other = checkpoint_message("chain", 8, "abc", "2026-01-01T00:00:00.000Z");
        assert!(!verify(key.public_key(), &other, &signature));
        let (stranger, _) = SigningKey::generate();
        assert!(!verify(stranger.public_key(), &message, &signature));
        assert!(SigningKey::from_base64("not base64!").is_err());
        assert!(SigningKey::from_base64(&STANDARD.encode([1u8; 16])).is_err());
    }
}
