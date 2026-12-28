//! Who may edit a space, and the signature that shows it.
//!
//! A space with an editor list takes ops and artifacts from the network only inside a *sealed*
//! frame: `0xC5 ‖ version ‖ key:32 ‖ signature ‖ frame`, signed with SLH-DSA-SHA2-128f
//! (FIPS 205) by a key on the list. The signature covers the space's name and the frame, so a
//! frame cannot be replayed into another space.
//!
//! It is the sender's signature, not the author's. An editor vouches for everything it passes on,
//! which leaves removal simple: what an editor took in before someone was removed keeps
//! travelling under that editor's own key, and nothing the removed key sends after it counts,
//! whatever date it claims. The price is that a replica that may not edit cannot answer others.
//!
//! Hellos and asks need no seal: anyone may read.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use fips205::slh_dsa_sha2_128f as slh;
use fips205::traits::{SerDes, Signer, Verifier};
use serde_json::{Value as Json, json};

use crate::chain::Seen;
use crate::cipher::{Cipher, Secret};
use crate::error::{HubError, HubResult};
use crate::roster;

pub(crate) type Key = [u8; slh::PK_LEN];

pub(crate) const SEALED_TAG: u8 = 0xC5;
const VERSION: u8 = 1;
const HEAD: usize = 2 + slh::PK_LEN;
/// What a seal adds to a frame.
pub(crate) const SEAL: usize = HEAD + slh::SIG_LEN;

/// The signature's context string: these keys sign nothing else under it.
const CONTEXT: &[u8] = b"nool/frame/1";

/// This hub's key pair.
pub(crate) struct Identity {
    secret: slh::PrivateKey,
    pub key: Key,
}

impl Identity {
    fn new(secret: slh::PrivateKey) -> Self {
        let key = secret.get_public_key().into_bytes();
        Identity { secret, key }
    }

    pub(crate) fn fresh() -> std::io::Result<Self> {
        slh::try_keygen().map(|(_, secret)| Self::new(secret)).map_err(std::io::Error::other)
    }

    /// The key kept in `dir`, or a new one put there. A file that is there and cannot be read is
    /// an error: a new key beside it would shut its owner out of their spaces.
    pub(crate) fn load_or_create(dir: &Path) -> std::io::Result<Self> {
        let path = dir.join("identity.key");
        match std::fs::read(&path) {
            Ok(bytes) => {
                let bad = |why: &str| std::io::Error::other(format!("{}: {why}", path.display()));
                let bytes: [u8; slh::SK_LEN] = bytes.try_into().map_err(|_| bad("not a key"))?;
                slh::PrivateKey::try_from_bytes(bytes).map(Self::new).map_err(bad)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let me = Self::fresh()?;
                write_whole(&path, &me.secret.clone().into_bytes(), true)?;
                Ok(me)
            }
            Err(e) => Err(e),
        }
    }

    /// What this hub's key on the chain is made from: one file to keep safe, not two.
    pub(crate) fn chain_seed(&self) -> [u8; 32] {
        blake3::derive_key("nool 2026-12-22 chain key", &self.secret.clone().into_bytes())
    }

    /// And what opens the parcels for it (handover.rs).
    pub(crate) fn card_seed(&self) -> [u8; 32] {
        blake3::derive_key("nool 2026-12-28 card", &self.secret.clone().into_bytes())
    }

    pub(crate) fn seal(&self, space: &str, frame: &[u8]) -> HubResult<Vec<u8>> {
        let signature = self
            .secret
            .try_sign(&signed(space, frame), CONTEXT, true)
            .map_err(|e| HubError::failed(format!("signing a frame: {e}")))?;
        let mut sealed = Vec::with_capacity(SEAL + frame.len());
        sealed.extend([SEALED_TAG, VERSION]);
        sealed.extend(self.key);
        sealed.extend(signature);
        sealed.extend(frame);
        Ok(sealed)
    }
}

fn signed(space: &str, frame: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(1 + space.len() + frame.len());
    m.push(space.len() as u8); // at most 64 (contract)
    m.extend(space.as_bytes());
    m.extend(frame);
    m
}

/// An admin also changes the list. A reader has the key and nothing else.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Role {
    Admin,
    Editor,
    Reader,
}

impl Role {
    pub(crate) fn edits(self) -> bool {
        self != Role::Reader
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Member {
    /// What an admin calls the key.
    pub name: String,
    pub role: Role,
    /// What they write to a space's channel with, as an admin. A list on the chain has it for all.
    pub chain: Option<[u8; 32]>,
}

pub(crate) type Members = BTreeMap<Key, Member>;

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Change {
    Put(Key, Member),
    Remove(Key),
}

impl Change {
    fn apply(&self, members: &mut Members) {
        match self {
            Change::Put(k, m) => drop(members.insert(*k, m.clone())),
            Change::Remove(k) => drop(members.remove(k)),
        }
    }
}

/// Where a list on the chain stands (chain.rs).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Anchor {
    pub channel: [u8; 32],
    /// Whether the channel is the space's, as far as this hub knows. Until then it is being asked
    /// for.
    pub claimed: bool,
    /// The space's keys, by epoch.
    pub keys: BTreeMap<u32, Secret>,
    /// The epoch the channel is at, and the hash of its key: this hub may lack the key itself.
    pub top: Option<(u32, Key)>,
    /// One made here for the epoch after that, kept before the chain is told of it.
    pub next: Option<(u32, Secret)>,
    /// Whether this hub is on the list, which shows without the key.
    pub on_list: bool,
    /// The one who parted this from an open space, until it is said there.
    pub offer: Option<String>,
    /// The list as the chain last had it.
    pub listed: Members,
    /// Changes made here that it has not shown yet, oldest first.
    pub pending: Vec<Change>,
    /// Whether the list has ever been final.
    pub settled: bool,
    /// What is in the way, and the last change that was not taken. Not kept.
    pub problem: Option<String>,
    pub refused: Option<String>,
}

impl Anchor {
    fn new(channel: [u8; 32], claimed: bool, pending: Vec<Change>) -> Self {
        Anchor {
            channel,
            claimed,
            keys: BTreeMap::new(),
            top: None,
            next: None,
            on_list: false,
            offer: None,
            listed: Members::new(),
            pending,
            settled: false,
            problem: None,
            refused: None,
        }
    }

    /// The key in force, if this hub has it.
    pub(crate) fn key(&self) -> Option<(u32, Secret)> {
        match self.top {
            Some((epoch, hash)) => {
                let secret = self.keys.get(&epoch)?;
                (roster::hash(&self.channel, epoch, secret) == hash).then_some((epoch, *secret))
            }
            // The first, on its way to the chain.
            None => self.keys.get(&0).filter(|_| !self.claimed).map(|k| (0, *k)),
        }
    }

    pub(crate) fn cipher(&self) -> Option<Cipher> {
        self.key().map(|(epoch, secret)| Cipher::of_epoch(secret, epoch))
    }

    /// The list in force.
    fn members(&self) -> Members {
        let mut members = self.listed.clone();
        self.pending.iter().for_each(|c| c.apply(&mut members));
        members
    }
}

/// Who may edit a space.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Access {
    /// None: anyone. With an anchor, its `members`.
    members: Option<Members>,
    anchor: Option<Anchor>,
    /// Whether this hub's key is among them.
    mine: bool,
}

impl Access {
    pub(crate) fn open() -> Self {
        Access { members: None, anchor: None, mine: true }
    }

    pub(crate) fn new(members: Option<Members>, me: &Key) -> Self {
        let mine = members.as_ref().is_none_or(|m| m.get(me).is_some_and(|m| m.role.edits()));
        Access { members, anchor: None, mine }
    }

    fn anchored(anchor: Anchor, me: &Key) -> Self {
        Access { anchor: Some(anchor.clone()), ..Self::new(Some(anchor.members()), me) }
    }

    pub(crate) fn anchor(&self) -> Option<&Anchor> {
        self.anchor.as_ref()
    }

    /// The list in `channel`, for one who was invited.
    pub(crate) fn follow(channel: [u8; 32], me: &Key) -> Self {
        Self::anchored(Anchor::new(channel, true, Vec::new()), me)
    }

    /// A list on its way to `channel`, with `me` its first admin, and the space's first key.
    pub(crate) fn found(channel: [u8; 32], me: &Key, my_chain: [u8; 32], name: &str, key: Secret) -> Self {
        let first = Member { name: name.into(), role: Role::Admin, chain: Some(my_chain) };
        let mut a = Anchor::new(channel, false, vec![Change::Put(*me, first)]);
        a.keys.insert(0, key);
        a.offer = Some(name.into());
        Self::anchored(a, me)
    }

    /// The same with its keys or its offer changed.
    pub(crate) fn with(&self, me: &Key, f: impl FnOnce(&mut Anchor)) -> Self {
        let Some(mut a) = self.anchor.clone() else { return self.clone() };
        f(&mut a);
        Self::anchored(a, me)
    }

    /// What the chain has shown since `at` was its channel.
    pub(crate) fn saw(&self, at: &[u8; 32], seen: Seen, me: &Key) -> Self {
        let Some(mut a) = self.anchor.clone().filter(|a| a.channel == *at) else { return self.clone() };
        a.claimed = seen.claimed;
        a.on_list = seen.on_list;
        a.keys.extend(seen.keys);
        a.next = seen.next;
        a.top = seen.top;
        a.settled = seen.settled;
        a.pending.drain(..seen.done.min(a.pending.len()));
        a.listed = seen.listed.unwrap_or(a.listed);
        a.problem = seen.problem;
        a.refused = seen.refused.or(a.refused);
        Self::anchored(a, me)
    }

    /// With a key that was handed over, if the chain says it is the one.
    pub(crate) fn given(&self, epoch: u32, secret: &Secret, me: &Key) -> Option<Self> {
        let a = self.anchor.as_ref()?;
        let right = a.top == Some((epoch, roster::hash(&a.channel, epoch, secret)));
        right.then(|| {
            self.with(me, |a| {
                a.keys.insert(epoch, *secret);
            })
        })
    }

    /// Whether the space has a key that this hub lacks.
    pub(crate) fn locked(&self) -> bool {
        self.anchor.as_ref().is_some_and(|a| a.key().is_none())
    }

    pub(crate) fn members(&self) -> Option<&Members> {
        self.members.as_ref()
    }

    pub(crate) fn guarded(&self) -> bool {
        self.members.is_some()
    }

    pub(crate) fn role(&self, key: &Key) -> Option<Role> {
        Some(self.members.as_ref()?.get(key)?.role)
    }

    /// The list after `me` changes it: only an admin does, and never to one without any.
    pub(crate) fn changed(&self, me: &Key, mut change: Change) -> HubResult<Self> {
        if self.role(me) != Some(Role::Admin) {
            return Err(HubError::not_admin());
        }
        let mut members = self.members.clone().unwrap_or_default();
        if let Change::Put(k, m) = &mut change {
            m.chain = m.chain.or_else(|| members.get(k)?.chain);
            if self.anchor.is_some() {
                whole(m)?;
            }
        }
        change.apply(&mut members);
        if !members.values().any(|m| m.role == Role::Admin) {
            return Err(HubError::invalid("a space needs an admin: make someone else one first"));
        }
        if let Some(mut a) = self.anchor.clone() {
            a.pending.push(change);
            a.refused = None;
            return Ok(Self::anchored(a, me));
        }
        Ok(Self::new(Some(members), me))
    }

    pub(crate) fn may_edit(&self) -> bool {
        self.mine
    }

    /// Whether a frame from `sender` (None: it is not sealed) may change the space.
    pub(crate) fn takes_from(&self, sender: Option<&Key>) -> bool {
        match (&self.members, sender) {
            (None, _) => true,
            (Some(members), Some(key)) => members.get(key).is_some_and(|m| m.role.edits()),
            (Some(_), None) => false,
        }
    }

    /// Takes a frame off the network apart: what it carries, and the key that sealed it. The
    /// signature is only checked (0.4 ms) when the key could matter; a stranger's comes back as
    /// None, like no seal at all. None for a frame that is damaged or forged.
    pub(crate) fn unseal<'a>(&self, space: &str, payload: &'a [u8]) -> Option<(&'a [u8], Option<Key>)> {
        if payload.first() != Some(&SEALED_TAG) {
            return Some((payload, None));
        }
        if payload.len() <= SEAL || payload[1] != VERSION {
            return None;
        }
        let key: Key = payload[2..HEAD].try_into().ok()?;
        if !self.guarded() || !self.takes_from(Some(&key)) {
            return Some((&payload[SEAL..], None));
        }
        let (frame, key) = opened(space, payload)?;
        Some((frame, Some(key)))
    }

    /// A space's list from its file. One that is there and does not read is an error: taking it
    /// for none would open the space.
    pub(crate) fn load(dir: &Path, space: &str, me: &Key) -> HubResult<Self> {
        let path = list_path(dir, space);
        let bad = |why: &str| HubError::failed(format!("the editor list {}: {why}", path.display()));
        let text = match std::fs::read(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::open()),
            Err(e) => return Err(bad(&e.to_string())),
        };
        let list: Json = serde_json::from_slice(&text).map_err(|e| bad(&e.to_string()))?;
        let members = list["members"].as_array().ok_or_else(|| bad("no `members`"))?;
        let key = |v: &Json| {
            let mut k: Key = [0; slh::PK_LEN];
            hex::decode_to_slice(v.as_str()?, &mut k).ok()?;
            Some(k)
        };
        let member = |v: &Json| {
            let k = key(&v["key"])?;
            let chain = if v["chain"].is_null() { None } else { Some(key(&v["chain"])?) };
            let role = match v["role"].as_str()? {
                "admin" => Role::Admin,
                "editor" => Role::Editor,
                "reader" => Role::Reader,
                _ => return None,
            };
            Some((k, Member { name: v["name"].as_str()?.into(), role, chain }))
        };
        let members = members.iter().map(member).collect::<Option<_>>().ok_or_else(|| bad("a member that is not one"))?;
        if list["channel"].is_null() {
            return Ok(Self::new(Some(members), me));
        }
        let change = |v: &Json| match v["remove"].as_str() {
            Some(_) => key(&v["remove"]).map(Change::Remove),
            None => member(v).map(|(k, m)| Change::Put(k, m)),
        };
        let numbered = |v: &Json| Some((u32::try_from(v[0].as_u64()?).ok()?, key(&v[1])?));
        let maybe = |v: &Json| if v.is_null() { Some(None) } else { numbered(v).map(Some) };
        let keys = list["keys"].as_array().and_then(|k| k.iter().map(numbered).collect::<Option<_>>());
        let pending = list["pending"].as_array().and_then(|p| p.iter().map(change).collect::<Option<_>>());
        let anchor = Anchor {
            channel: key(&list["channel"]).ok_or_else(|| bad("a channel that is not one"))?,
            claimed: list["claimed"].as_bool().ok_or_else(|| bad("no `claimed`"))?,
            keys: keys.ok_or_else(|| bad("a key that is not one"))?,
            top: maybe(&list["top"]).ok_or_else(|| bad("a key that is not one"))?,
            next: maybe(&list["next"]).ok_or_else(|| bad("a key that is not one"))?,
            on_list: list["on_list"] == true,
            offer: list["offer"].as_str().map(String::from),
            listed: members,
            pending: pending.ok_or_else(|| bad("a change that is not one"))?,
            settled: list["settled"].as_bool().ok_or_else(|| bad("no `settled`"))?,
            problem: None,
            refused: None,
        };
        Ok(Self::anchored(anchor, me))
    }

    pub(crate) fn save(&self, dir: &Path, space: &str) -> std::io::Result<()> {
        let path = list_path(dir, space);
        match &self.members {
            Some(members) => {
                let role = |r| match r {
                    Role::Admin => "admin",
                    Role::Editor => "editor",
                    Role::Reader => "reader",
                };
                let numbered = |(n, k): (u32, Key)| json!([n, hex::encode(k)]);
                let member = |k: &Key, m: &Member| {
                    json!({ "key": hex::encode(k), "name": m.name, "role": role(m.role), "chain": m.chain.map(hex::encode) })
                };
                let list = |members: &Members| members.iter().map(|(k, m)| member(k, m)).collect::<Vec<_>>();
                let file = match &self.anchor {
                    None => json!({ "members": list(members) }),
                    Some(a) => json!({
                        "members": list(&a.listed),
                        "channel": hex::encode(a.channel),
                        "claimed": a.claimed,
                        "settled": a.settled,
                        "keys": a.keys.iter().map(|(n, k)| numbered((*n, *k))).collect::<Vec<_>>(),
                        "top": a.top.map(numbered),
                        "next": a.next.map(numbered),
                        "on_list": a.on_list,
                        "offer": a.offer,
                        "pending": a.pending.iter().map(|c| match c {
                            Change::Put(k, m) => member(k, m),
                            Change::Remove(k) => json!({ "remove": hex::encode(k) }),
                        }).collect::<Vec<_>>(),
                    }),
                };
                write_whole(&path, file.to_string().as_bytes(), self.anchor.is_some())
            }
            None => match std::fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
                _ => Ok(()),
            },
        }
    }
}

/// What a sealed frame carries and the key that sealed it, whoever's that is.
pub(crate) fn opened<'a>(space: &str, payload: &'a [u8]) -> Option<(&'a [u8], Key)> {
    if payload.len() <= SEAL || payload[..2] != [SEALED_TAG, VERSION] {
        return None;
    }
    let key: Key = payload[2..HEAD].try_into().ok()?;
    let frame = &payload[SEAL..];
    let signature = payload[HEAD..SEAL].try_into().ok()?;
    let public = slh::PublicKey::try_from_bytes(key).ok()?;
    public.verify(&signed(space, frame), signature, CONTEXT).then_some((frame, key))
}

/// A list on the chain needs both of someone's keys.
fn whole(m: &Member) -> HubResult<()> {
    match m.chain {
        Some(_) => Ok(()),
        None => Err(HubError::invalid(format!("half of {}'s key is missing: ask them to copy it again", m.name))),
    }
}

fn list_path(dir: &Path, space: &str) -> PathBuf {
    dir.join(format!("{space}.access"))
}

/// Writes a file whole or not at all.
pub(crate) fn write_whole(path: &Path, bytes: &[u8], private: bool) -> std::io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    // A leftover would keep its own permissions.
    let _ = std::fs::remove_file(&tmp);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    if private {
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    }
    #[cfg(not(unix))]
    let _ = private;
    let mut file = options.open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, path)
}

#[cfg(test)]
#[path = "access_tests.rs"]
mod tests;
