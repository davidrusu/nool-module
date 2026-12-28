//! How a space's key gets to somebody who may have it, over a network anyone can listen to.
//!
//! Every hub has a *card*: two public keys, X25519 and ML-KEM-768 (FIPS 203). The key is
//! encrypted for both together, so it stays secret for as long as either holds: the one is old and
//! well tried, the other withstands a quantum computer, also one that is built years after the
//! message was recorded.
//!
//! A parcel: `X25519 key of its own:32 ‖ ML-KEM ciphertext:1088 ‖ encrypted key:48`. It does not
//! say who packed it. That the key is the right one shows by its hash on the chain (chain.rs).

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use ml_kem::kem::{Decapsulate, Encapsulate, KeyExport};
use ml_kem::{DecapsulationKey768, EncapsulationKey768, SharedKey};
use x25519_dalek::{X25519_BASEPOINT_BYTES, x25519};

use crate::cipher::{Secret, fresh};
use crate::error::{HubError, HubResult};

const KEM_KEY: usize = 1184;
const KEM_TEXT: usize = 1088;
pub(crate) const CARD: usize = 32 + KEM_KEY;
pub(crate) const PARCEL: usize = 32 + KEM_TEXT + 32 + 16;

/// What opens the parcels for this hub's card.
pub(crate) struct Opener {
    x: Secret,
    kem: DecapsulationKey768,
    card: Vec<u8>,
}

impl Opener {
    /// Made from the hub's own secret, so the card stays the same.
    pub(crate) fn new(seed: &Secret) -> Self {
        let x = blake3::derive_key("nool 2026-12-28 card x25519", seed);
        let mut wide = [0; 64];
        blake3::Hasher::new_derive_key("nool 2026-12-28 card ml-kem").update(seed).finalize_xof().fill(&mut wide);
        let kem = DecapsulationKey768::from_seed(wide.into());
        let mut card = x25519(x, X25519_BASEPOINT_BYTES).to_vec();
        card.extend_from_slice(&kem.encapsulation_key().to_bytes());
        Opener { x, kem, card }
    }

    pub(crate) fn card(&self) -> &[u8] {
        &self.card
    }

    /// The key in a parcel for this hub, packed for the same `purpose`.
    pub(crate) fn open(&self, parcel: &[u8], purpose: &[u8]) -> Option<Secret> {
        let (head, body) = parcel.split_at_checked(32 + KEM_TEXT).filter(|_| parcel.len() == PARCEL)?;
        let by_x = x25519(self.x, head[..32].try_into().ok()?);
        let by_kem = self.kem.decapsulate(head[32..].try_into().ok()?);
        let key = wrap(&by_x, &by_kem, head, &self.card)?;
        key.decrypt(&XNonce::default(), Payload { msg: body, aad: purpose }).ok()?.try_into().ok()
    }
}

/// `secret` for the owner of `card` alone.
pub(crate) fn pack(card: &[u8], secret: &Secret, purpose: &[u8]) -> HubResult<Vec<u8>> {
    let bad = || HubError::invalid("a card that is not one");
    let (x, kem) = card.split_at_checked(32).ok_or_else(bad)?;
    let kem = EncapsulationKey768::new(&kem.try_into().map_err(|_| bad())?).map_err(|_| bad())?;
    let mine = fresh()?;
    let (text, by_kem) = kem.encapsulate();
    let mut parcel = x25519(mine, X25519_BASEPOINT_BYTES).to_vec();
    parcel.extend_from_slice(&text);
    let by_x = x25519(mine, x.try_into().map_err(|_| bad())?);
    let key = wrap(&by_x, &by_kem, &parcel, card).ok_or_else(bad)?;
    // The key is used this once, so any nonce will do.
    let body = key
        .encrypt(&XNonce::default(), Payload { msg: secret, aad: purpose })
        .map_err(|_| HubError::failed("a key could not be encrypted"))?;
    parcel.extend(body);
    Ok(parcel)
}

/// The key of a parcel, from both secrets and all that was public about them. None for an X25519
/// key that gives everybody the same secret.
fn wrap(by_x: &Secret, by_kem: &SharedKey, head: &[u8], card: &[u8]) -> Option<XChaCha20Poly1305> {
    if *by_x == [0; 32] {
        return None;
    }
    let mut h = blake3::Hasher::new_derive_key("nool 2026-12-28 parcel");
    h.update(by_x).update(by_kem).update(head).update(card);
    Some(XChaCha20Poly1305::new(&(*h.finalize().as_bytes()).into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_parcel_opens_for_its_card_and_its_purpose_alone() {
        let (ann, bob) = (Opener::new(&[1; 32]), Opener::new(&[2; 32]));
        assert_eq!(ann.card(), Opener::new(&[1; 32]).card(), "it stays the same");
        assert_eq!(ann.card().len(), CARD);
        let secret = [7; 32];
        let parcel = pack(ann.card(), &secret, b"garden 3").unwrap();
        assert_eq!(parcel.len(), PARCEL);
        assert_eq!(ann.open(&parcel, b"garden 3"), Some(secret));
        assert_eq!(ann.open(&parcel, b"garden 4"), None);
        assert_eq!(bob.open(&parcel, b"garden 3"), None);
        assert_ne!(parcel, pack(ann.card(), &secret, b"garden 3").unwrap());
        for i in (0..parcel.len()).step_by(7).chain([parcel.len() - 1]) {
            let mut bad = parcel.clone();
            bad[i] ^= 1;
            assert_eq!(ann.open(&bad, b"garden 3"), None, "byte {i}");
        }
        assert_eq!(ann.open(&parcel[..PARCEL - 1], b"garden 3"), None);
        assert_eq!(ann.open(&[], b"garden 3"), None);
    }

    #[test]
    fn half_a_card_is_none() {
        let card = Opener::new(&[1; 32]).card().to_vec();
        for bad in [&card[..0], &card[..32], &card[..CARD - 1]] {
            assert!(pack(bad, &[7; 32], b"").is_err());
        }
        // An X25519 key of small order: the secret would be zero, whoever packs it.
        let weak = [&[0; 32][..], &card[32..]].concat();
        assert!(pack(&weak, &[7; 32], b"").is_err());
    }
}
