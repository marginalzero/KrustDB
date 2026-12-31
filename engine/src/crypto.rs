//! NaCl-compatible public-key boxes and Ed25519 signatures for host
//! modules. Their keys and nonces are their own: nothing here shares the
//! master or per-file keys of encrypted files. The primitives come from
//! established libraries (`crypto_box`, `ed25519-dalek`); this module only
//! fixes the formats.

use crypto_box::{
    PublicKey, SalsaBox, SecretKey,
    aead::{Aead, generic_array::GenericArray},
};
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};

/// The public key of a box secret key (Curve25519).
pub fn box_public_key(secret: &[u8; 32]) -> [u8; 32] {
    *SecretKey::from(*secret).public_key().as_bytes()
}

/// NaCl's `crypto_box`: XSalsa20-Poly1305 under the key shared by our
/// secret and their public key. The 16-byte tag comes first, as
/// `crypto_box_easy` writes it. A nonce must never be reused for one pair.
pub fn seal_box(their_public: &[u8; 32], our_secret: &[u8; 32], nonce: &[u8; 24], message: &[u8]) -> Vec<u8> {
    SalsaBox::new(&PublicKey::from(*their_public), &SecretKey::from(*our_secret))
        .encrypt(GenericArray::from_slice(nonce), message)
        .expect("a box encrypts any message")
}

/// Open a box sealed by [`seal_box`], or `None` when it does not
/// authenticate.
pub fn open_box(their_public: &[u8; 32], our_secret: &[u8; 32], nonce: &[u8; 24], sealed: &[u8]) -> Option<Vec<u8>> {
    SalsaBox::new(&PublicKey::from(*their_public), &SecretKey::from(*our_secret))
        .decrypt(GenericArray::from_slice(nonce), sealed)
        .ok()
}

/// The Ed25519 public key of a 32-byte secret seed.
pub fn signing_public_key(seed: &[u8; 32]) -> [u8; 32] {
    SigningKey::from_bytes(seed).verifying_key().to_bytes()
}

/// An Ed25519 signature (RFC 8032).
pub fn sign(seed: &[u8; 32], message: &[u8]) -> [u8; 64] {
    SigningKey::from_bytes(seed).sign(message).to_bytes()
}

/// Whether `signature` is `public`'s signature of `message`, by the strict
/// rules: no small-order keys or non-canonical encodings.
pub fn verify(public: &[u8; 32], message: &[u8], signature: &[u8; 64]) -> bool {
    VerifyingKey::from_bytes(public).is_ok_and(|key| key.verify_strict(message, &Signature::from_bytes(signature)).is_ok())
}
