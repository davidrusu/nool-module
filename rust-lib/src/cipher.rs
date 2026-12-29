//! What keeps a space's traffic to those who have its secret.
//!
//! Everything a space sends, carets and hellos too, travels encrypted (XChaCha20-Poly1305), on
//! topics that are hashes of the secret: the network sees neither name nor text. The documents
//! are not changed by it: ops and their ids are the same in every space, and a replica that
//! answers another encrypts anew what it holds.
//!
//! A space's secret is drawn at random and travels in its link: whoever has it reads and writes.
//! There is no other kind of space, only links that are kept and links that are posted.
//!
//! Delivery parts topics over its shards by the application and the version in them alone, so the
//! version has a byte of the hash: otherwise all of Nool would be on one shard.
//!
//! A frame: `0xC7 ‖ version ‖ epoch:4 ‖ nonce:24 ‖ ciphertext ‖ tag:16`, authenticated together
//! with its topic. Inside, the frame is followed by 0x80 and zeros up to a multiple of 256 bytes,
//! so its size does not tell one keystroke from the next. The epoch counts keys: that of a link is
//! the only one, and a space that goes by a channel gets another when someone is removed.
//!
//! Here a space is `<name>~<id>`: the id, made from the secret, tells apart two of one name. The
//! secret is in `<space>.key`, and without that file the space does not open. One that goes by a
//! channel is `<name>~<id>~<tag>`, the id that of the space it parted from and the tag the start of
//! the channel; its keys are with its list (access.rs). It has a topic more, its *door*, which
//! everybody who was invited can work out: there one asks for the key, and is given it.

use std::path::{Path, PathBuf};

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};

use crate::access::write_whole;
use crate::error::{HubError, HubResult};

pub(crate) type Secret = [u8; 32];

const TAG: u8 = 0xC7;
/// Of what is inside. 2: ops as bundles.
const VERSION: u8 = 2;
const NONCE: usize = 24;
const HEAD: usize = 2 + 4 + NONCE;
const PAD: usize = 256;
/// The most that encryption adds to a frame.
pub(crate) const OVERHEAD: usize = HEAD + PAD + 16;

/// Parts a space's name from its id.
pub(crate) const MARK: char = '~';
pub(crate) type Id = [u8; 8];

/// The number goes up when replicas could no longer read each other. 4: no key from a name.
const TOPIC_PREFIX: &str = "/nool/4-";

/// Editor state must never mix with CRDT frames, so each has a topic of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stream {
    Frames,
    Presence,
}

pub(crate) struct Cipher {
    secret: Secret,
    epoch: u32,
    key: XChaCha20Poly1305,
    frames: String,
    presence: String,
}

impl Cipher {
    pub(crate) fn new(secret: Secret) -> Self {
        Self::of_epoch(secret, 0)
    }

    /// Where to ask for the key of a space that goes by a channel. No secret: the invite has it all.
    pub(crate) fn door(id: &Id, channel: &Secret) -> Self {
        let mut h = blake3::Hasher::new_derive_key("nool 2026-12-28 door");
        Self::new(*h.update(id).update(channel).finalize().as_bytes())
    }

    pub(crate) fn of_epoch(secret: Secret, epoch: u32) -> Self {
        let hash = hex::encode(&blake3::derive_key("nool 2026-12-28 topic", &secret)[..17]);
        let (room, lane) = hash.split_at(32);
        Cipher {
            secret,
            epoch,
            key: XChaCha20Poly1305::new(&blake3::derive_key("nool 2026-12-28 frame key", &secret).into()),
            frames: format!("{TOPIC_PREFIX}{lane}/{room}/proto"),
            presence: format!("{TOPIC_PREFIX}{lane}/{room}/presence"),
        }
    }

    pub(crate) fn secret(&self) -> &Secret {
        &self.secret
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
        out.extend(self.epoch.to_le_bytes());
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
        if payload.len() < HEAD || payload[..2] != [TAG, VERSION] || payload[2..6] != self.epoch.to_le_bytes() {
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
pub(crate) fn space_of(name: &str, secret: &Secret) -> String {
    format!("{name}{MARK}{}", hex::encode(&blake3::derive_key("nool 2026-12-28 space id", secret)[..size_of::<Id>()]))
}

/// And one that goes by a channel.
pub(crate) fn listed(name: &str, id: &Id, channel: &Secret) -> String {
    format!("{name}{MARK}{}{MARK}{}", hex::encode(id), hex::encode(&channel[..size_of::<Id>()]))
}

/// A space's name, its id, and whether it goes by a channel. None for what is no space's.
pub(crate) fn parts(space: &str) -> Option<(&str, Id, bool)> {
    let mut parts = space.split(MARK);
    let name = parts.next().filter(|n| !n.is_empty())?;
    let hex = |p: &str| {
        let mut id = Id::default();
        hex::decode_to_slice(p, &mut id).ok().map(|()| id)
    };
    let id = hex(parts.next()?)?;
    let listed = parts.next().map(hex);
    (listed != Some(None) && parts.next().is_none()).then_some((name, id, listed.is_some()))
}

/// A space's cipher, its secret from `dir`.
pub(crate) fn load(dir: &Path, space: &str) -> HubResult<Cipher> {
    let (name, _) = space.split_once(MARK).ok_or_else(by_link)?;
    let path = key_path(dir, space);
    let bytes = std::fs::read(&path)
        .map_err(|e| HubError::failed(format!("this space's key cannot be read ({e}): open it with its link again")))?;
    let secret = Secret::try_from(bytes)
        .ok()
        .filter(|s| space_of(name, s) == space)
        .ok_or_else(|| HubError::failed("this space's key is damaged: open it with its link again"))?;
    Ok(Cipher::new(secret))
}

pub(crate) fn by_link() -> HubError {
    HubError::invalid("a space is opened with its link")
}

/// Keeps a space's secret, for `load`.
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
        let (a, b) = (Cipher::new([1; 32]), Cipher::new([2; 32]));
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
    fn spaces_part_over_the_shards_and_the_topics_of_one_do_not() {
        // What delivery hashes: `/<application>/<version>/<name>/<encoding>`.
        let lane = |c: &Cipher, s| c.topic(s).split('/').nth(2).unwrap().to_string();
        let mut lanes = std::collections::HashSet::new();
        for i in 0..64 {
            let c = Cipher::new([i; 32]);
            assert_eq!(c.topic(Stream::Frames).split('/').count(), 5);
            assert_eq!(lane(&c, Stream::Frames), lane(&c, Stream::Presence));
            lanes.insert(lane(&c, Stream::Frames));
        }
        assert!(lanes.len() > 40);
    }

    #[test]
    fn a_space_without_its_key_does_not_open() {
        let dir = std::env::temp_dir().join(format!("nool-cipher-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let secret = fresh().unwrap();
        let space = space_of("lab", &secret);
        assert!(load(&dir, &space).is_err());
        keep(&dir, &space, &secret).unwrap();
        assert_eq!(load(&dir, &space).unwrap().secret(), &secret);
        keep(&dir, &space, &[7; 32]).unwrap();
        assert!(load(&dir, &space).is_err(), "another space's key");
        assert!(load(&dir, "lab").is_err(), "a name alone opens nothing");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
