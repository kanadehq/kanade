//! Out-of-band Agent identity for typed deployment telemetry. These domains
//! are separate from each other and from Backend command signatures.

use std::path::Path;

use base64::{Engine, engine::general_purpose::STANDARD};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};

pub const HEADER: &str = "Kanade-Deploy-Identity";

#[derive(Clone, Copy)]
pub enum Domain {
    Heartbeat,
    Result,
}

impl Domain {
    fn material(self, body: &[u8]) -> Vec<u8> {
        let prefix: &[u8] = match self {
            Self::Heartbeat => b"kanade.deploy.heartbeat.v1\0",
            Self::Result => b"kanade.deploy.result.v1\0",
        };
        let mut bytes = Vec::with_capacity(prefix.len() + body.len());
        bytes.extend_from_slice(prefix);
        bytes.extend_from_slice(body);
        bytes
    }
}

pub fn load_signer(path: &Path) -> Result<SigningKey, String> {
    let raw = std::fs::read_to_string(path).map_err(|_| "cannot read deployment identity file")?;
    decode_key(raw.trim())
        .map(|bytes| SigningKey::from_bytes(&bytes))
        .ok_or_else(|| "deployment identity file must contain a base64 Ed25519 seed".into())
}

pub fn decode_key(raw: &str) -> Option<[u8; 32]> {
    let mut key = [0; 32];
    (STANDARD.decode_slice(raw, &mut key).ok()? == key.len()).then_some(key)
}

pub fn decode_public_key(raw: &str) -> Option<[u8; 32]> {
    let bytes = decode_key(raw)?;
    let key = VerifyingKey::from_bytes(&bytes).ok()?;
    (!key.is_weak()).then_some(bytes)
}

pub fn sign(key: &SigningKey, domain: Domain, body: &[u8]) -> String {
    STANDARD.encode(key.sign(&domain.material(body)).to_bytes())
}

pub fn verify(key: &[u8; 32], domain: Domain, body: &[u8], header: &str) -> bool {
    let Ok(key) = VerifyingKey::from_bytes(key) else {
        return false;
    };
    let mut signature = [0; 64];
    STANDARD.decode_slice(header, &mut signature).ok() == Some(64)
        && key
            .verify_strict(&domain.material(body), &Signature::from_bytes(&signature))
            .is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_payload_key_and_domain_are_bound() {
        let key = SigningKey::from_bytes(&[42; 32]);
        let public = key.verifying_key().to_bytes();
        let body = b"{\"pc_id\":\"A\"}";
        let signature = sign(&key, Domain::Heartbeat, body);
        assert_eq!(decode_key(&STANDARD.encode(public)), Some(public));
        assert!(verify(&public, Domain::Heartbeat, body, &signature));
        assert!(!verify(&public, Domain::Result, body, &signature));
        assert!(!verify(&public, Domain::Heartbeat, b"{}", &signature));
        assert!(!verify(&[7; 32], Domain::Heartbeat, body, &signature));
    }
}
