//! What keeps a space's traffic to those who have its secret.
//!
//! Everything a space sends, carets and hellos too, travels encrypted (XChaCha20-Poly1305), on
//! topics that are hashes of the secret: the network sees neither name nor text. The documents
//! are not changed by it: ops and their ids are the same in every space, and a replica that
//! answers another encrypts anew what it holds.
//!
//! A *private* space's secret is drawn at random and travels in its link. Whoever has it reads
//! and writes. A *public* space's is made from its name, so that anyone who knows the name has it.
//!
//! A frame: `0xC7 ‖ version ‖ epoch:4 ‖ nonce:24 ‖ ciphertext ‖ tag:16`, authenticated together
//! with its topic. Inside, the frame is followed by 0x80 and zeros up to a multiple of 256 bytes,
//! so its size does not tell one keystroke from the next. The epoch counts keys; there is but one
//! until spaces have editor lists that change it.
//!
//! Here a private space is `<name>~<id>`: the id, made from the secret, tells apart two of one
//! name. The secret is in `<space>.key`. Without that file the space does not open: under its
//! name alone it would be public.

use std::path::{Path, PathBuf};

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};

use crate::access::write_whole;
use crate::error::{HubError, HubResult};

pub(crate) type Secret = [u8; 32];

const TAG: u8 = 0xC7;
const VERSION: u8 = 1;
const EPOCH: u32 = 0;
const NONCE: usize = 24;
const HEAD: usize = 2 + 4 + NONCE;
const PAD: usize = 256;
/// The most that encryption adds to a frame.
pub(crate) const OVERHEAD: usize = HEAD + PAD + 16;

/// Parts a private space's name from its id.
pub(crate) const MARK: char = '~';
const ID: usize = 8;

/// The number goes up when replicas could no longer read each other. 3: all is encrypted.
const TOPIC_PREFIX: &str = "/nool/3/";

/// Editor state must never mix with CRDT frames, so each has a topic of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stream {
    Frames,
    Presence,
}

pub(crate) struct Cipher {
    /// None: made from the name.
    secret: Option<Secret>,
    key: XChaCha20Poly1305,
    frames: String,
    presence: String,
}

impl Cipher {
    fn new(root: &Secret, secret: Option<Secret>) -> Self {
        let room = hex::encode(&blake3::derive_key("nool 2026-12-28 topic", root)[..16]);
        Cipher {
            secret,
            key: XChaCha20Poly1305::new(&blake3::derive_key("nool 2026-12-28 frame key", root).into()),
            frames: format!("{TOPIC_PREFIX}{room}/proto"),
            presence: format!("{TOPIC_PREFIX}{room}/presence"),
        }
    }

    pub(crate) fn public(name: &str) -> Self {
        Self::new(&blake3::derive_key("nool 2026-12-28 public space", name.as_bytes()), None)
    }

    pub(crate) fn private(secret: Secret) -> Self {
        Self::new(&secret, Some(secret))
    }

    pub(crate) fn secret(&self) -> Option<&Secret> {
        self.secret.as_ref()
    }

    pub(crate) fn topic(&self, stream: Stream) -> &str {
        match stream {
            Stream::Frames => &self.frames,
            Stream::Presence => &self.presence,
        }
    }

    pub(crate) fn stream(&self, topic: &str) -> Option<Stream> {
        [Stream::Frames, Stream::Presence].into_iter().find(|s| self.topic(*s) == topic)
    }

    pub(crate) fn encrypt(&self, stream: Stream, frame: &[u8]) -> HubResult<Vec<u8>> {
        let mut out = vec![TAG, VERSION];
        out.extend(EPOCH.to_le_bytes());
        out.resize(HEAD, 0);
        getrandom::getrandom(&mut out[HEAD - NONCE..]).map_err(|e| HubError::failed(e.to_string()))?;
        let mut padded = Vec::with_capacity(frame.len() + PAD);
        padded.extend(frame);
        padded.push(0x80);
        padded.resize(padded.len().next_multiple_of(PAD), 0);
        let body = self
            .key
            .encrypt(XNonce::from_slice(&out[HEAD - NONCE..]), Payload { msg: &padded, aad: &self.bound(stream, &out) })
            .map_err(|_| HubError::failed("a frame could not be encrypted"))?;
        out.extend(body);
        Ok(out)
    }

    /// None for anything not encrypted with this key for this topic.
    pub(crate) fn decrypt(&self, stream: Stream, payload: &[u8]) -> Option<Vec<u8>> {
        if payload.len() < HEAD || payload[..2] != [TAG, VERSION] || payload[2..6] != EPOCH.to_le_bytes() {
            return None;
        }
        let (head, body) = payload.split_at(HEAD);
        let nonce = XNonce::from_slice(&head[HEAD - NONCE..]);
        let mut frame = self.key.decrypt(nonce, Payload { msg: body, aad: &self.bound(stream, head) }).ok()?;
        let end = frame.iter().rposition(|b| *b != 0)?;
        (frame[end] == 0x80).then(|| frame.truncate(end))?;
        Some(frame)
    }

    fn bound(&self, stream: Stream, head: &[u8]) -> Vec<u8> {
        [&head[..HEAD - NONCE], self.topic(stream).as_bytes()].concat()
    }
}

pub(crate) fn fresh() -> HubResult<Secret> {
    let mut secret = [0; 32];
    getrandom::getrandom(&mut secret).map_err(|e| HubError::failed(e.to_string()))?;
    Ok(secret)
}

/// What the space of this name and secret is called here.
pub(crate) fn private_name(name: &str, secret: &Secret) -> String {
    format!("{name}{MARK}{}", hex::encode(&blake3::derive_key("nool 2026-12-28 space id", secret)[..ID]))
}

pub(crate) fn is_private(space: &str) -> bool {
    space.contains(MARK)
}

/// A space's cipher, its secret from `dir` if it is private.
pub(crate) fn load(dir: &Path, space: &str) -> HubResult<Cipher> {
    let Some((name, _)) = space.split_once(MARK) else { return Ok(Cipher::public(space)) };
    let path = key_path(dir, space);
    let bytes = std::fs::read(&path)
        .map_err(|e| HubError::failed(format!("this private space's key cannot be read ({e}): open it with its link again")))?;
    let secret = Secret::try_from(bytes)
        .ok()
        .filter(|s| private_name(name, s) == space)
        .ok_or_else(|| HubError::failed("this private space's key is damaged: open it with its link again"))?;
    Ok(Cipher::private(secret))
}

/// Keeps a private space's secret, for `load`.
pub(crate) fn keep(dir: &Path, space: &str, secret: &Secret) -> HubResult<()> {
    write_whole(&key_path(dir, space), secret, true).map_err(|e| HubError::failed(format!("saving the space's key: {e}")))
}

fn key_path(dir: &Path, space: &str) -> PathBuf {
    dir.join(format!("{space}.key"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_secret_opens_it_and_only_where_it_was_sent() {
        let (a, b) = (Cipher::private([1; 32]), Cipher::private([2; 32]));
        for len in [0, 1, 254, 255, 256, 257, 100_000] {
            let frame = vec![0; len]; // zeros, like the padding
            let sent = a.encrypt(Stream::Frames, &frame).unwrap();
            assert!(sent.len() <= len + OVERHEAD);
            assert_eq!(a.decrypt(Stream::Frames, &sent), Some(frame));
            assert_eq!(a.decrypt(Stream::Presence, &sent), None);
            assert_eq!(b.decrypt(Stream::Frames, &sent), None);
        }
        let mut sent = a.encrypt(Stream::Frames, b"text").unwrap();
        assert_ne!(sent, a.encrypt(Stream::Frames, b"text").unwrap());
        assert_eq!(sent.len(), a.encrypt(Stream::Frames, b"longer text").unwrap().len());
        for i in 0..sent.len() {
            sent[i] ^= 1;
            assert_eq!(a.decrypt(Stream::Frames, &sent), None, "byte {i}");
            sent[i] ^= 1;
            assert_eq!(a.decrypt(Stream::Frames, &sent[..i]), None);
        }
    }

    #[test]
    fn a_public_space_is_its_name_and_a_private_one_is_not() {
        let sent = Cipher::public("garden").encrypt(Stream::Frames, b"x").unwrap();
        assert!(Cipher::public("garden").decrypt(Stream::Frames, &sent).is_some());
        assert!(Cipher::public("gardens").decrypt(Stream::Frames, &sent).is_none());
        let topics = [Cipher::public("garden"), Cipher::private([1; 32]), Cipher::private([2; 32])]
            .map(|c| c.topic(Stream::Frames).to_string());
        assert!(topics[0] != topics[1] && topics[1] != topics[2] && !topics[0].contains("garden"));
    }

    #[test]
    fn a_private_space_without_its_key_does_not_open() {
        let dir = std::env::temp_dir().join(format!("nool-cipher-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let secret = fresh().unwrap();
        let space = private_name("lab", &secret);
        assert!(load(&dir, &space).is_err());
        keep(&dir, &space, &secret).unwrap();
        assert_eq!(load(&dir, &space).unwrap().secret(), Some(&secret));
        keep(&dir, &space, &[7; 32]).unwrap();
        assert!(load(&dir, &space).is_err(), "another space's key");
        assert!(load(&dir, "lab").unwrap().secret().is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
