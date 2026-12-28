//! Asking for what one lacks in a space with an editor list: its key, or to be let in or to edit.
//!
//! A request is a sealed frame (access.rs): `0xC6 ‖ asked ms:8 ‖ what:1 ‖ chain key:32 ‖ card ‖
//! name`. The seal shows that the key is the asker's; the name is only what they call themselves.
//! It goes to the space's door (cipher.rs), which one reaches with no more than the invite.
//!
//! Someone on the list who lacks the key is given it by whoever hears them first, encrypted for
//! their card (handover.rs): `0xC8 ‖ epoch:4 ‖ whose:32 ‖ parcel`. It is not sealed: the hash of
//! the key is on the chain. When a key is new, the hub that made it hands it to all whose card it
//! has heard. Someone who is not on the list is kept for an admin's answer, which holds until the
//! same key asks anew: the same request, come again, is known by when it was made.
//!
//! No one need be there: delivery keeps messages, and gives a node those it missed on the topics it
//! had. That leaves out who had left the space (a topic taken anew gets no history), or was away for
//! longer than the network keeps things, and a send that failed. So a request to edit is said again
//! when Nool starts and when someone arrives. One for the key, without which nobody is seen to
//! arrive, is said again after a while, and that doubles.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value as Json, json};

use crate::access::{Access, Key, Role, SEAL, SEALED_TAG, write_whole};
use crate::cipher::Secret;
use crate::exchange::jitter;
use crate::handover::{CARD, PARCEL};

const REQUEST_TAG: u8 = 0xC6;
const PARCEL_TAG: u8 = 0xC8;
const HEAD: usize = 1 + 8 + 1 + 32 + CARD;
pub(crate) const NAME_MAX: usize = 64;

/// How soon at the earliest one is said again.
const GAP: Duration = Duration::from_secs(120);
/// For the key: at first, and at most.
const KEY_GAP: Duration = Duration::from_secs(20);
const KEY_GAP_MAX: Duration = Duration::from_secs(1800);
/// Those who have the key wait up to this long, so that one of them answers and not all.
const ANSWER: Duration = Duration::from_secs(3);
/// One nobody has answered by then is said no more, nor heard.
const FOR_MS: u64 = 30 * 24 * 3600 * 1000;
/// Keys are free: past these, new requests are dropped, and old answers forgotten.
const MAX_HELD: usize = 100;
const MAX_ANSWERED: usize = 1000;
/// Keys that came before the chain told of them.
const MAX_EARLY: usize = 4;

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Request {
    pub name: String,
    pub chain: Key,
    pub asked_ms: u64,
    /// Whether it is for the key: the asker reads nothing yet.
    pub key: bool,
    pub card: Vec<u8>,
}

/// This hub's own.
struct Mine {
    request: Request,
    sent: Option<Instant>,
    /// Someone came who may be an admin.
    again: bool,
    gap: Duration,
}

impl Mine {
    fn new(request: Request) -> Self {
        Mine { request, sent: None, again: false, gap: KEY_GAP }
    }
}

#[derive(Default)]
pub(crate) struct Requests {
    mine: Option<Mine>,
    /// Waiting for an answer from this hub's user.
    held: BTreeMap<Key, Request>,
    /// When the last request answered here was made, by key.
    answered: BTreeMap<Key, u64>,
    /// Of those on the list, as heard.
    cards: BTreeMap<Key, Vec<u8>>,
    /// Who is to be given the key, and when.
    wanted: BTreeMap<Key, Instant>,
    /// Keys given to this hub that are not yet known to be right.
    early: Vec<(u32, Secret)>,
}

/// Whether a frame off the network may be one, before its seal is looked at.
pub(crate) fn is_one(payload: &[u8]) -> bool {
    payload.first() == Some(&SEALED_TAG) && payload.get(SEAL) == Some(&REQUEST_TAG)
}

/// A request as a frame, still to be sealed.
fn encode(r: &Request) -> Vec<u8> {
    let mut f = Vec::with_capacity(HEAD + r.name.len());
    f.push(REQUEST_TAG);
    f.extend(r.asked_ms.to_le_bytes());
    f.push(u8::from(r.key));
    f.extend(r.chain);
    f.extend(&r.card);
    f.extend(r.name.as_bytes());
    f
}

fn decode(frame: &[u8], now_ms: u64) -> Option<Request> {
    if frame.len() < HEAD || frame.len() > HEAD + NAME_MAX || frame[0] != REQUEST_TAG {
        return None;
    }
    let asked_ms = u64::from_le_bytes(frame[1..9].try_into().ok()?);
    if now_ms.saturating_sub(asked_ms) > FOR_MS {
        return None;
    }
    let name = std::str::from_utf8(&frame[HEAD..]).ok()?;
    let (chain, card) = (frame[10..42].try_into().ok()?, frame[42..HEAD].to_vec());
    Some(Request { name: tidy(name), chain, asked_ms, key: frame[9] == 1, card })
}

/// What a parcel says beside the key.
pub(crate) fn purpose(space: &str, epoch: u32) -> Vec<u8> {
    [&epoch.to_le_bytes()[..], space.as_bytes()].concat()
}

pub(crate) fn parcel_frame(epoch: u32, to: &Key, parcel: &[u8]) -> Vec<u8> {
    [&[PARCEL_TAG][..], &epoch.to_le_bytes(), to, parcel].concat()
}

/// The epoch, whose it is, and the parcel.
pub(crate) fn parcel_in(frame: &[u8]) -> Option<(u32, Key, &[u8])> {
    if frame.len() != 1 + 4 + 32 + PARCEL || frame[0] != PARCEL_TAG {
        return None;
    }
    Some((u32::from_le_bytes(frame[1..5].try_into().ok()?), frame[5..37].try_into().ok()?, &frame[37..]))
}

/// A name fit for a list: one line.
fn tidy(name: &str) -> String {
    name.split(|c: char| c.is_control() || c.is_whitespace()).filter(|w| !w.is_empty()).collect::<Vec<_>>().join(" ")
}

impl Requests {
    /// Asks, or asks anew. The caller has seen that there is something to ask for.
    pub(crate) fn ask(&mut self, request: Request) {
        self.mine = Some(Mine::new(Request { name: tidy(&request.name), ..request }));
    }

    /// When this hub's user asked.
    pub(crate) fn asked_ms(&self) -> Option<u64> {
        Some(self.mine.as_ref()?.request.asked_ms)
    }

    pub(crate) fn someone_came(&mut self) {
        if let Some(m) = &mut self.mine {
            m.again = true;
        }
    }

    /// The frame to seal and send by `now`.
    pub(crate) fn due(&mut self, now: Instant, now_ms: u64) -> Option<Vec<u8>> {
        let m = self.mine.as_mut()?;
        if now_ms.saturating_sub(m.request.asked_ms) > FOR_MS {
            return None;
        }
        let wait = |t: Instant| if m.request.key { now < t + m.gap } else { !m.again || now < t + GAP };
        if m.sent.is_some_and(wait) {
            return None;
        }
        if m.sent.is_some() {
            m.gap = (m.gap * 2).min(KEY_GAP_MAX);
        }
        (m.sent, m.again) = (Some(now), false);
        Some(encode(&m.request))
    }

    /// Takes note of what `from` asks in `frame`. False: nothing new to keep.
    pub(crate) fn hear(&mut self, access: &Access, me: &Key, from: Key, frame: &[u8], now: Instant, now_ms: u64) -> bool {
        let Some(r) = decode(frame, now_ms).filter(|_| from != *me) else { return false };
        let role = access.role(&from);
        if role.is_some() {
            if r.key {
                self.wanted.entry(from).or_insert(now + jitter(ANSWER));
            }
            if self.cards.insert(from, r.card.clone()).as_ref() != Some(&r.card) && r.key {
                return true;
            }
        }
        let answered = role.is_some_and(|role| r.key || role.edits());
        if access.role(me) != Some(Role::Admin) || answered {
            return false;
        }
        if self.answered.get(&from).is_some_and(|t| r.asked_ms <= *t) {
            return false;
        }
        match self.held.get(&from) {
            Some(old) if r.asked_ms <= old.asked_ms => return false,
            None if self.held.len() >= MAX_HELD => return false,
            _ => {}
        }
        self.held.insert(from, r);
        true
    }

    /// Somebody was given the key of the epoch in force.
    pub(crate) fn given(&mut self, to: &Key) {
        self.wanted.remove(to);
    }

    /// Everybody on the list is to be given a key that was made here.
    pub(crate) fn hand_out(&mut self, now: Instant) {
        self.wanted.extend(self.cards.keys().map(|k| (*k, now)));
    }

    /// Whom to give the key by `now`, and their cards.
    pub(crate) fn parcels(&mut self, access: &Access, now: Instant) -> Vec<(Key, Vec<u8>)> {
        let due: Vec<Key> = self.wanted.iter().filter(|(_, t)| **t <= now).map(|(k, _)| *k).collect();
        due.into_iter()
            .filter_map(|k| {
                self.wanted.remove(&k);
                access.role(&k)?;
                Some((k, self.cards.get(&k)?.clone()))
            })
            .collect()
    }

    pub(crate) fn keep_early(&mut self, epoch: u32, secret: Secret) {
        self.early.push((epoch, secret));
        if self.early.len() > MAX_EARLY {
            self.early.remove(0);
        }
    }

    pub(crate) fn early(&self) -> &[(u32, Secret)] {
        &self.early
    }

    /// Those waiting, first come first.
    pub(crate) fn waiting(&self) -> Vec<(&Key, &Request)> {
        let mut all: Vec<_> = self.held.iter().collect();
        all.sort_by_key(|(k, r)| (r.asked_ms, **k));
        all
    }

    pub(crate) fn count(&self) -> usize {
        self.held.len()
    }

    /// Answered, one way or the other. False: there was none.
    pub(crate) fn dismiss(&mut self, key: &Key) -> bool {
        let Some(r) = self.held.remove(key) else { return false };
        self.answered.insert(*key, r.asked_ms);
        while self.answered.len() > MAX_ANSWERED {
            let oldest = self.answered.iter().min_by_key(|(_, t)| **t).map(|(k, _)| *k);
            oldest.map(|k| self.answered.remove(&k));
        }
        true
    }

    /// The list is `access` now: what that answers. Whether anything changed.
    pub(crate) fn settle(&mut self, access: &Access, me: &Key, now: Instant) -> bool {
        if access.locked() {
            return false; // it cannot be read
        }
        let has = |r: &Request| access.may_edit() || r.key && access.role(me).is_some();
        let mut changed = self.mine.take_if(|m| has(&m.request)).is_some();
        self.early.clear();
        if access.guarded() {
            let cards = self.cards.len();
            self.cards.retain(|k, _| access.role(k).is_some());
            changed |= self.cards.len() != cards;
        }
        // Only an admin has anything to answer.
        if access.role(me) != Some(Role::Admin) {
            changed |= !self.held.is_empty();
            self.held.clear();
            return changed;
        }
        let listed: Vec<Key> =
            self.held.iter().filter(|(k, r)| access.role(k).is_some_and(|role| r.key || role.edits())).map(|(k, _)| *k).collect();
        for k in listed {
            if let Some(r) = self.held.get(&k) {
                self.cards.insert(k, r.card.clone());
                if r.key {
                    self.wanted.insert(k, now);
                }
            }
            changed |= self.dismiss(&k);
        }
        changed
    }

    /// From the space's file. Nothing here is worth failing a join over: one that does not read
    /// is no requests, and who still wants something says so again.
    pub(crate) fn load(dir: &Path, space: &str) -> Self {
        let read = || {
            let file: Json = serde_json::from_slice(&std::fs::read(path(dir, space)).ok()?).ok()?;
            let key = |v: &Json| {
                let mut k: Key = [0; 32];
                hex::decode_to_slice(v.as_str()?, &mut k).ok()?;
                Some(k)
            };
            let card = |v: &Json| hex::decode(v["card"].as_str()?).ok().filter(|c| c.len() == CARD);
            let request = |v: &Json| {
                Some(Request {
                    name: v["name"].as_str()?.into(),
                    chain: key(&v["chain"])?,
                    asked_ms: v["asked"].as_u64()?,
                    key: v["wants_key"] == true,
                    card: card(v)?,
                })
            };
            Some(Requests {
                mine: request(&file["mine"]).map(Mine::new),
                held: file["held"].as_array()?.iter().map(|v| Some((key(&v["key"])?, request(v)?))).collect::<Option<_>>()?,
                answered: file["answered"].as_array()?.iter().map(|v| Some((key(&v["key"])?, v["asked"].as_u64()?))).collect::<Option<_>>()?,
                cards: file["cards"].as_array()?.iter().map(|v| Some((key(&v["key"])?, card(v)?))).collect::<Option<_>>()?,
                ..Requests::default()
            })
        };
        read().unwrap_or_default()
    }

    pub(crate) fn save(&self, dir: &Path, space: &str) -> std::io::Result<()> {
        let request = |r: &Request| {
            json!({ "name": r.name, "chain": hex::encode(r.chain), "asked": r.asked_ms, "wants_key": r.key, "card": hex::encode(&r.card) })
        };
        let file = json!({
            "mine": self.mine.as_ref().map(|m| request(&m.request)),
            "held": self.held.iter().map(|(k, r)| {
                let mut v = request(r);
                v["key"] = hex::encode(k).into();
                v
            }).collect::<Vec<_>>(),
            "answered": self.answered.iter().map(|(k, t)| json!({ "key": hex::encode(k), "asked": t })).collect::<Vec<_>>(),
            "cards": self.cards.iter().map(|(k, c)| json!({ "key": hex::encode(k), "card": hex::encode(c) })).collect::<Vec<_>>(),
        });
        write_whole(&path(dir, space), file.to_string().as_bytes(), false)
    }
}

fn path(dir: &Path, space: &str) -> PathBuf {
    dir.join(format!("{space}.requests"))
}

#[cfg(test)]
#[path = "requests_tests.rs"]
mod tests;
