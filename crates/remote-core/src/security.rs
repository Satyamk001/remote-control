use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use rand::rngs::OsRng;
use rand::RngCore;
use std::fs;
use std::path::PathBuf;
use tracing::{info, error};

pub struct Identity {
    pub signing_key: SigningKey,
    pub verifying_key: VerifyingKey,
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{:02X}", b);
    }
    out
}

fn hex_decode(input: &str) -> Option<Vec<u8>> {
    let s = input.trim();
    if s.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    for i in (0..s.len()).step_by(2) {
        let byte = u8::from_str_radix(&s[i..i + 2], 16).ok()?;
        out.push(byte);
    }
    Some(out)
}

/// Short, human-friendly device ID derived from a full Ed25519 public key
/// (e.g. "0039-2A6B"). The full public key remains the cryptographic identity.
pub fn short_device_id_from_hex(public_key_hex: &str) -> String {
    let upper = public_key_hex.to_uppercase();
    let prefix: String = upper.chars().take(8).collect();
    if prefix.len() == 8 {
        format!("{}-{}", &prefix[..4], &prefix[4..])
    } else {
        prefix
    }
}

/// Verify an Ed25519 signature over a UTF-8 message with a hex-encoded public
/// key and hex-encoded signature. Returns false for any malformed input.
pub fn verify_hex(public_key_hex: &str, message: &str, signature_hex: &str) -> bool {
    let pk_bytes = match hex_decode(public_key_hex) {
        Some(b) if b.len() == 32 => b,
        _ => return false,
    };
    let sig_bytes = match hex_decode(signature_hex) {
        Some(b) if b.len() == 64 => b,
        _ => return false,
    };
    let mut pk_arr = [0u8; 32];
    pk_arr.copy_from_slice(&pk_bytes);
    let verifying_key = match VerifyingKey::from_bytes(&pk_arr) {
        Ok(vk) => vk,
        Err(_) => return false,
    };
    let mut sig_arr = [0u8; 64];
    sig_arr.copy_from_slice(&sig_bytes);
    let signature = Signature::from_bytes(&sig_arr);
    verifying_key.verify(message.as_bytes(), &signature).is_ok()
}

/// Cryptographically random nonce for replay-protected auth proofs.
pub fn random_nonce_hex() -> String {
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes);
    hex_encode(&bytes)
}

impl Identity {
    /// Full public key as uppercase hex (64 characters).
    pub fn public_key_hex(&self) -> String {
        hex_encode(&self.verifying_key.to_bytes())
    }

    /// Short shareable/discovery Device ID (e.g. "0039-2A6B").
    pub fn short_device_id(&self) -> String {
        short_device_id_from_hex(&self.public_key_hex())
    }

    /// Sign a UTF-8 message and return the signature as hex.
    pub fn sign_hex(&self, message: &str) -> String {
        hex_encode(&self.signing_key.sign(message.as_bytes()).to_bytes())
    }

    pub fn load_or_generate(app_data_dir: PathBuf) -> Self {
        let key_path = app_data_dir.join("identity.key");

        if key_path.exists() {
            if let Ok(key_bytes) = fs::read(&key_path) {
                if key_bytes.len() == 32 {
                    let mut bytes = [0u8; 32];
                    bytes.copy_from_slice(&key_bytes);
                    let signing_key = SigningKey::from_bytes(&bytes);
                    let verifying_key = signing_key.verifying_key();
                    info!("Loaded existing device identity key.");
                    return Self { signing_key, verifying_key };
                }
            }
        }

        info!("Generating new device identity key...");
        let mut csprng = OsRng;
        let signing_key = SigningKey::generate(&mut csprng);
        
        if let Err(e) = fs::write(&key_path, signing_key.to_bytes()) {
            error!("Failed to save identity key: {}", e);
        }

        Self {
            verifying_key: signing_key.verifying_key(),
            signing_key,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_identity() -> Identity {
        let signing_key = SigningKey::from_bytes(&[7u8; 32]);
        let verifying_key = signing_key.verifying_key();
        Identity { signing_key, verifying_key }
    }

    #[test]
    fn short_device_id_is_stable_and_formatted() {
        let id = test_identity();
        let short = id.short_device_id();
        assert_eq!(short.len(), 9);
        assert_eq!(&short[4..5], "-");
        assert_eq!(short, short_device_id_from_hex(&id.public_key_hex()));
    }

    #[test]
    fn signature_verifies_and_tampering_fails() {
        let id = test_identity();
        let msg = "[\"offer\",\"session-1\",\"ABCD-EF12\"]";
        let sig = id.sign_hex(msg);
        assert!(verify_hex(&id.public_key_hex(), msg, &sig));
        assert!(!verify_hex(&id.public_key_hex(), &format!("{} ", msg), &sig));
        let mut tampered = sig.clone();
        tampered.replace_range(0..2, if sig.starts_with("00") { "11" } else { "00" });
        assert!(!verify_hex(&id.public_key_hex(), msg, &tampered));
    }

    #[test]
    fn malformed_inputs_are_rejected() {
        assert!(!verify_hex("not-hex", "msg", "00"));
        assert!(!verify_hex("00", "msg", "00"));
        assert!(!verify_hex("", "", ""));
    }
}
