use crate::error::{OrcError, Result};
use crypto_box::aead::AeadInPlace;
use crypto_box::{PublicKey, SalsaBox, SecretKey};

const NONCE: usize = 24;
const TAG: usize = 16;

/// Orca E2EE v1: `nonce(24) || crypto_box_easy_afternm(message)` (the 16-byte MAC, then the ciphertext) under the
/// key shared between a fresh client key pair and the runtime's static public key.
pub struct Channel {
    pub public_key: [u8; 32],
    sealer: SalsaBox,
}

impl Channel {
    pub fn new(peer_key: &[u8]) -> Result<Self> {
        let peer: [u8; 32] = peer_key.try_into().map_err(|_| OrcError::new("Invalid runtime public key."))?;
        let mut secret = [0u8; 32];
        getrandom::getrandom(&mut secret).map_err(|_| OrcError::new("Cannot establish runtime encryption."))?;
        let secret = SecretKey::from(secret);
        let public_key = *secret.public_key().as_bytes();
        Ok(Channel { public_key, sealer: SalsaBox::new(&PublicKey::from(peer), &secret) })
    }

    pub fn seal(&self, message: &[u8]) -> Result<Vec<u8>> {
        let mut nonce = [0u8; NONCE];
        getrandom::getrandom(&mut nonce).map_err(|_| OrcError::new("Encryption failed."))?;
        let mut body = message.to_vec();
        let tag = self
            .sealer
            .encrypt_in_place_detached(&nonce.into(), b"", &mut body)
            .map_err(|_| OrcError::new("Encryption failed."))?;
        let mut out = Vec::with_capacity(NONCE + TAG + body.len());
        out.extend_from_slice(&nonce);
        out.extend_from_slice(&tag);
        out.extend_from_slice(&body);
        Ok(out)
    }

    pub fn open(&self, bundle: &[u8]) -> Result<Vec<u8>> {
        if bundle.len() < NONCE + TAG || bundle.len() > 64 << 20 {
            return Err(OrcError::new("Invalid encrypted frame size."));
        }
        let nonce: [u8; NONCE] = bundle[..NONCE].try_into().unwrap();
        let tag: [u8; TAG] = bundle[NONCE..NONCE + TAG].try_into().unwrap();
        let mut body = bundle[NONCE + TAG..].to_vec();
        self.sealer
            .decrypt_in_place_detached(&nonce.into(), b"", &mut body, &tag.into())
            .map_err(|_| OrcError::new("Runtime frame authentication failed."))?;
        Ok(body)
    }
}
