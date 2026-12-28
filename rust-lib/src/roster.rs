//! What a space's channel has of its list, which all the world can read: sealed with the space's
//! key, so that only those in the space learn who is in it.
//!
//! The space's key changes when someone is removed; the keys are counted by *epoch*. Of each the
//! channel has a hash, by which a key somebody hands over is known to be the right one, and the
//! key before it, encrypted with it: who has the newest has them all, and reads the rows that were
//! written under older ones.

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};

use crate::access::{Key, Member, Role};
use crate::cipher::Secret;
use crate::error::{HubError, HubResult};

const NONCE: usize = 24;

/// What the channel knows an epoch's key by.
pub(crate) fn hash(channel: &Key, epoch: u32, secret: &Secret) -> Key {
    let mut h = blake3::Hasher::new_derive_key("nool 2026-12-28 key hash");
    h.update(channel).update(&epoch.to_le_bytes()).update(secret);
    *h.finalize().as_bytes()
}

/// Whose row it is, for those who know their key.
pub(crate) fn row_id(channel: &Key, key: &Key) -> Key {
    let mut h = blake3::Hasher::new_derive_key("nool 2026-12-28 row id");
    h.update(channel).update(key);
    *h.finalize().as_bytes()
}

fn seal(purpose: &str, secret: &Secret, bound: &[&[u8]], text: &[u8]) -> HubResult<Vec<u8>> {
    let mut out = vec![0; NONCE];
    getrandom::getrandom(&mut out).map_err(|e| HubError::failed(e.to_string()))?;
    let key = XChaCha20Poly1305::new(&blake3::derive_key(purpose, secret).into());
    let sealed = key
        .encrypt(XNonce::from_slice(&out), Payload { msg: text, aad: &bound.concat() })
        .map_err(|_| HubError::failed("the list could not be encrypted"))?;
    out.extend(sealed);
    Ok(out)
}

fn open(purpose: &str, secret: &Secret, bound: &[&[u8]], sealed: &[u8]) -> Option<Vec<u8>> {
    let (nonce, text) = sealed.split_at_checked(NONCE)?;
    let key = XChaCha20Poly1305::new(&blake3::derive_key(purpose, secret).into());
    key.decrypt(XNonce::from_slice(nonce), Payload { msg: text, aad: &bound.concat() }).ok()
}

const ROW: &str = "nool 2026-12-28 row";
const BEFORE: &str = "nool 2026-12-28 key before";

/// `key ‖ chain key ‖ role ‖ name`. Who is an admin the channel says itself.
pub(crate) fn seal_row(channel: &Key, secret: &Secret, key: &Key, m: &Member) -> HubResult<Vec<u8>> {
    let mut text = [&key[..], &m.chain.unwrap_or_default()].concat();
    text.push(u8::from(m.role == Role::Reader));
    text.extend(m.name.as_bytes());
    seal(ROW, secret, &[channel, &row_id(channel, key)], &text)
}

pub(crate) fn open_row(channel: &Key, secret: &Secret, id: &Key, sealed: &[u8], admins: &[Key]) -> Option<(Key, Member)> {
    let text = open(ROW, secret, &[channel, id], sealed)?;
    let (key, rest) = text.split_first_chunk::<32>()?;
    let (chain, rest) = rest.split_first_chunk::<32>()?;
    let (reads, name) = rest.split_first()?;
    if row_id(channel, key) != *id {
        return None;
    }
    let role = match reads {
        _ if admins.contains(chain) => Role::Admin,
        0 => Role::Editor,
        _ => Role::Reader,
    };
    Some((*key, Member { name: std::str::from_utf8(name).ok()?.into(), role, chain: Some(*chain) }))
}

/// The key of the epoch before, for those who have this one.
pub(crate) fn seal_before(channel: &Key, secret: &Secret, before: &Secret) -> HubResult<Vec<u8>> {
    seal(BEFORE, secret, &[channel], before)
}

pub(crate) fn open_before(channel: &Key, secret: &Secret, sealed: &[u8]) -> Option<Secret> {
    open(BEFORE, secret, &[channel], sealed)?.try_into().ok()
}
